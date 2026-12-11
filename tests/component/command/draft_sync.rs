//! Draft publishing against an owned fake provider and private real draft files.
use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

use awman::command::work_item::draft_sync::{
    DraftSync, DraftSyncError, DraftSyncEvent, DraftSyncMode, DraftSyncRequest, RunningDraftSync,
    SyncPauseReason,
};
use awman::data::fs::context_dirs::ContextDirResolver;
use awman::data::fs::work_item_draft::WorkItemDraft;
use awman::data::issue::{Issue, IssueOperation, IssueSourceError};
use awman::engine::issue::IssueSource;
use awman_test_support::{TestCase, TestSandbox};
use tokio::sync::mpsc::{self, UnboundedReceiver};

#[derive(Clone, Debug, PartialEq, Eq)]
enum Call {
    Create(String, String),
    Fetch,
    Update(String),
}

enum Failure {
    Transient,
    Auth,
    Permission,
    CreateTimeout,
    UnknownCreate,
    RateLimited,
}

#[derive(Default)]
struct Gate {
    released: Mutex<bool>,
    ready: Condvar,
}
impl Gate {
    fn wait(&self) {
        let mut released = self.released.lock().unwrap();
        while !*released {
            released = self.ready.wait(released).unwrap();
        }
    }
    fn release(&self) {
        *self.released.lock().unwrap() = true;
        self.ready.notify_all();
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        // A failing assertion must not leave a blocking provider thread alive.
        self.source.gate.release();
    }
}

struct FakeSource {
    remote: Mutex<Issue>,
    calls: Mutex<Vec<Call>>,
    attempts: mpsc::UnboundedSender<Call>,
    failures: Mutex<VecDeque<Failure>>,
    gate: Gate,
    block_once: Mutex<bool>,
}
impl FakeSource {
    fn record(&self, call: Call) {
        self.calls.lock().unwrap().push(call.clone());
        self.attempts.send(call).unwrap();
    }
    fn mutate(&self, body: &str) -> Result<Issue, IssueSourceError> {
        let block = std::mem::take(&mut *self.block_once.lock().unwrap());
        if block {
            self.gate.wait();
        }
        let provider = "fake".to_string();
        if let Some(failure) = self.failures.lock().unwrap().pop_front() {
            return Err(match failure {
                Failure::Transient => IssueSourceError::Network {
                    provider,
                    detail: "offline".into(),
                },
                Failure::Auth => IssueSourceError::Unauthorized {
                    provider,
                    hint: "sign in".into(),
                },
                Failure::Permission => IssueSourceError::Forbidden {
                    provider,
                    hint: "read only".into(),
                },
                Failure::CreateTimeout => IssueSourceError::Timeout {
                    provider,
                    operation: IssueOperation::Create,
                },
                Failure::UnknownCreate => IssueSourceError::CreateOutcomeUnknown {
                    provider,
                    detail: "response lost".into(),
                },
                Failure::RateLimited => IssueSourceError::RateLimited {
                    provider,
                    retry_after: None,
                },
            });
        }
        let mut issue = self.remote.lock().unwrap();
        issue.body = body.into();
        Ok(issue.clone())
    }
    fn mutations(&self) -> Vec<Call> {
        self.calls
            .lock()
            .unwrap()
            .iter()
            .filter(|c| !matches!(c, Call::Fetch))
            .cloned()
            .collect()
    }
}
impl IssueSource for FakeSource {
    fn provider_name(&self) -> &str {
        "fake"
    }
    fn provider_prefix(&self) -> &str {
        "fake"
    }
    fn issue_identifier(&self, _: &Issue) -> String {
        "7".into()
    }
    fn fetch_issue(&self, _: &str, _: &Path) -> Result<Issue, IssueSourceError> {
        self.record(Call::Fetch);
        Ok(self.remote.lock().unwrap().clone())
    }
    fn create_issue(&self, title: &str, body: &str, _: &Path) -> Result<Issue, IssueSourceError> {
        self.record(Call::Create(title.into(), body.into()));
        self.mutate(body)
    }
    fn update_issue(&self, _: &Issue, body: &str) -> Result<Issue, IssueSourceError> {
        self.record(Call::Update(body.into()));
        self.mutate(body)
    }
}

struct Fixture {
    _sandbox: TestSandbox,
    source: Arc<FakeSource>,
    draft: Option<WorkItemDraft>,
    path: PathBuf,
    attempts: UnboundedReceiver<Call>,
}
impl Fixture {
    fn new(id: &'static str) -> Self {
        let sandbox = TestSandbox::for_test(TestCase::component(id));
        let resolver = ContextDirResolver::at_home(sandbox.awman_home());
        let paths = resolver.work_item_draft_paths(None, &sandbox.work(), uuid::Uuid::new_v4());
        let draft = WorkItemDraft::create(paths, "seed\n").unwrap();
        let path = draft.paths().host_path.clone();
        let (attempts, receiver) = mpsc::unbounded_channel();
        let source = Arc::new(FakeSource {
            remote: Mutex::new(Issue {
                source_id: "https://tracker.example/items/7".into(),
                id: "7".into(),
                number: Some(7),
                title: "User title".into(),
                body: "seed\n".into(),
                provider: "fake".into(),
                linear: None,
            }),
            calls: Mutex::new(vec![]),
            attempts,
            failures: Mutex::new(VecDeque::new()),
            gate: Gate::default(),
            block_once: Mutex::new(false),
        });
        Self {
            _sandbox: sandbox,
            source,
            draft: Some(draft),
            path,
            attempts: receiver,
        }
    }
    fn start(&mut self, create: bool) -> (RunningDraftSync, UnboundedReceiver<DraftSyncEvent>) {
        let mode = if create {
            DraftSyncMode::Create {
                title: "User title".into(),
            }
        } else {
            DraftSyncMode::Update {
                issue: self.source.remote.lock().unwrap().clone(),
            }
        };
        DraftSync::start(DraftSyncRequest {
            draft: self.draft.take().unwrap(),
            seeded_body: "seed\n".into(),
            mode,
            source: self.source.clone(),
            git_root: self._sandbox.work(),
        })
    }
    fn edit(&self, body: &str) {
        std::fs::write(&self.path, body).unwrap();
    }
    async fn call(&mut self) -> Call {
        tokio::time::timeout(Duration::from_secs(120), self.attempts.recv())
            .await
            .unwrap()
            .unwrap()
    }
    /// The next provider mutation. Production re-fetches the issue before
    /// every update (the conflict check); those reads are expected and skipped.
    async fn mutation(&mut self) -> Call {
        loop {
            match self.call().await {
                Call::Fetch => continue,
                other => return other,
            }
        }
    }
}

async fn event(events: &mut UnboundedReceiver<DraftSyncEvent>) -> DraftSyncEvent {
    tokio::time::timeout(Duration::from_secs(120), events.recv())
        .await
        .unwrap()
        .unwrap()
}
fn remaining(events: &mut UnboundedReceiver<DraftSyncEvent>) -> Vec<DraftSyncEvent> {
    let mut result = vec![];
    while let Ok(event) = events.try_recv() {
        result.push(event);
    }
    result
}

#[tokio::test(start_paused = true)]
async fn interview_creates_once_then_updates_and_emits_only_one_url() {
    let mut f = Fixture::new(
        "command::draft_sync::interview_creates_once_then_updates_and_emits_only_one_url",
    );
    let (running, mut events) = f.start(true);
    f.edit("first edit");
    assert!(matches!(
        event(&mut events).await,
        DraftSyncEvent::Created {
            number: Some(7),
            ..
        }
    ));
    f.edit("second edit");
    while f.call().await != Call::Update("second edit".into()) {}
    f.edit("final edit");
    let outcome = running.stop().await.unwrap().final_upload().await.unwrap();
    assert!(outcome.uploaded);
    assert_eq!(outcome.issue.unwrap().body, "final edit");
    assert_eq!(
        f.source.mutations(),
        vec![
            Call::Create("User title".into(), "first edit".into()),
            Call::Update("second edit".into()),
            Call::Update("final edit".into())
        ]
    );
    assert!(remaining(&mut events).is_empty());
    assert!(!f.path.exists());
}

#[tokio::test(start_paused = true)]
async fn no_edits_and_empty_drafts_make_no_api_calls() {
    for content in ["seed\n", "", " \n\t"] {
        let mut f =
            Fixture::new("command::draft_sync::no_edits_and_empty_drafts_make_no_api_calls");
        let (running, mut events) = f.start(true);
        f.edit(content);
        tokio::time::advance(Duration::from_secs(90)).await;
        let outcome = running.stop().await.unwrap().final_upload().await.unwrap();
        assert!(outcome.issue.is_none());
        assert!(!outcome.uploaded);
        assert!(f.source.calls.lock().unwrap().is_empty());
        assert!(remaining(&mut events).is_empty());
        assert!(!f.path.exists());
    }
}

#[tokio::test(start_paused = true)]
async fn final_upload_covers_edits_inside_the_debounce_window_and_current_is_a_noop() {
    let mut f = Fixture::new("command::draft_sync::final_upload_covers_edits_inside_the_debounce_window_and_current_is_a_noop");
    let (running, mut events) = f.start(false);
    f.edit("last second edit");
    let outcome = running.stop().await.unwrap().final_upload().await.unwrap();
    assert!(outcome.uploaded);
    assert_eq!(
        f.source.mutations(),
        vec![Call::Update("last second edit".into())]
    );
    assert!(remaining(&mut events).is_empty());

    let mut f = Fixture::new("command::draft_sync::final_upload_covers_edits_inside_the_debounce_window_and_current_is_a_noop_current");
    let (running, mut events) = f.start(true);
    f.edit("published");
    assert!(matches!(
        event(&mut events).await,
        DraftSyncEvent::Created { .. }
    ));
    let calls = f.source.calls.lock().unwrap().len();
    let outcome = running.stop().await.unwrap().final_upload().await.unwrap();
    assert!(!outcome.uploaded);
    assert_eq!(f.source.calls.lock().unwrap().len(), calls);
}

#[cfg(unix)]
#[tokio::test(start_paused = true)]
async fn a_symlink_swap_during_polling_is_never_uploaded_and_finalization_keeps_it() {
    let mut f = Fixture::new("command::draft_sync::a_symlink_swap_during_polling_is_never_uploaded_and_finalization_keeps_it");
    let (running, mut events) = f.start(true);
    tokio::task::yield_now().await;
    let secret = f._sandbox.tmp().join("secret");
    std::fs::write(&secret, "HOST SECRET").unwrap();
    std::fs::remove_file(&f.path).unwrap();
    std::os::unix::fs::symlink(&secret, &f.path).unwrap();
    assert!(matches!(
        event(&mut events).await,
        DraftSyncEvent::Warning { .. }
    ));
    let result = running.stop().await.unwrap().final_upload().await;
    assert!(matches!(result, Err(DraftSyncError::Read { .. })));
    assert!(f.source.calls.lock().unwrap().is_empty());
    assert!(f.path.symlink_metadata().unwrap().file_type().is_symlink());
    assert_eq!(std::fs::read_to_string(secret).unwrap(), "HOST SECRET");
}

#[tokio::test(start_paused = true)]
async fn transient_failures_retry_and_report_only_once_per_episode() {
    let mut f = Fixture::new(
        "command::draft_sync::transient_failures_retry_and_report_only_once_per_episode",
    );
    f.source
        .failures
        .lock()
        .unwrap()
        .extend([Failure::Transient, Failure::Transient]);
    let (running, mut events) = f.start(true);
    f.edit("edited");
    assert!(matches!(
        event(&mut events).await,
        DraftSyncEvent::Warning { .. }
    ));
    assert!(matches!(
        event(&mut events).await,
        DraftSyncEvent::Created { .. }
    ));
    let outcome = running.stop().await.unwrap().final_upload().await.unwrap();
    assert!(!outcome.uploaded);
    assert_eq!(f.source.mutations().len(), 3);
    assert!(remaining(&mut events).is_empty());
}

#[tokio::test(start_paused = true)]
async fn auth_permission_and_uncertain_creates_never_retry_even_at_exit() {
    for (failure, reason) in [
        (Failure::Auth, SyncPauseReason::Authentication),
        (Failure::Permission, SyncPauseReason::Permission),
        (
            Failure::CreateTimeout,
            SyncPauseReason::CreateOutcomeUnknown,
        ),
        (
            Failure::UnknownCreate,
            SyncPauseReason::CreateOutcomeUnknown,
        ),
    ] {
        let mut f = Fixture::new(
            "command::draft_sync::auth_permission_and_uncertain_creates_never_retry_even_at_exit",
        );
        f.source.failures.lock().unwrap().push_back(failure);
        let (running, mut events) = f.start(true);
        f.edit("edited");
        let message = event(&mut events).await;
        if reason == SyncPauseReason::CreateOutcomeUnknown {
            assert!(
                matches!(message, DraftSyncEvent::Warning { message } if message.contains("check tracker before retrying"))
            );
        }
        tokio::time::advance(Duration::from_secs(90)).await;
        f.edit("another edit");
        let result = running.stop().await.unwrap().final_upload().await;
        assert!(
            matches!(result, Err(DraftSyncError::Paused { reason: actual, .. }) if actual == reason)
        );
        assert_eq!(f.source.mutations().len(), 1);
        assert!(f.path.exists());
        assert!(remaining(&mut events).is_empty());
    }
}

#[tokio::test(start_paused = true)]
async fn remote_edits_pause_amend_and_interview_updates() {
    for create in [false, true] {
        let mut f =
            Fixture::new("command::draft_sync::remote_edits_pause_amend_and_interview_updates");
        let (running, mut events) = f.start(create);
        if create {
            f.edit("first edit");
            assert!(matches!(
                event(&mut events).await,
                DraftSyncEvent::Created { .. }
            ));
        }
        f.source.remote.lock().unwrap().body = "someone else's edit".into();
        f.edit("my edit");
        assert!(
            matches!(event(&mut events).await, DraftSyncEvent::Warning { message } if message.contains("changed on the tracker"))
        );
        f.edit("later edit");
        let result = running.stop().await.unwrap().final_upload().await;
        assert!(matches!(
            result,
            Err(DraftSyncError::Paused {
                reason: SyncPauseReason::RemoteConflict,
                ..
            })
        ));
        assert_eq!(f.source.remote.lock().unwrap().body, "someone else's edit");
        assert_eq!(f.source.mutations().len(), usize::from(create));
        assert!(f.path.exists());
    }
}

#[tokio::test(start_paused = true)]
async fn line_ending_changes_do_not_cause_false_conflicts() {
    let mut f =
        Fixture::new("command::draft_sync::line_ending_changes_do_not_cause_false_conflicts");
    let (running, _) = f.start(false);
    f.source.remote.lock().unwrap().body = "seed\r\n".into();
    f.edit("edit\n");
    let outcome = running.stop().await.unwrap().final_upload().await.unwrap();
    assert!(outcome.uploaded);
    assert_eq!(outcome.issue.unwrap().body, "edit\n");
}

#[tokio::test(start_paused = true)]
async fn stopping_waits_for_an_in_flight_request_then_final_publishes_the_latest_edit() {
    let mut f = Fixture::new("command::draft_sync::stopping_waits_for_an_in_flight_request_then_final_publishes_the_latest_edit");
    *f.source.block_once.lock().unwrap() = true;
    let (running, mut events) = f.start(true);
    f.edit("first");
    assert_eq!(
        f.call().await,
        Call::Create("User title".into(), "first".into())
    );
    f.edit("latest");
    let stopped = tokio::spawn(running.stop());
    tokio::task::yield_now().await;
    assert!(
        !stopped.is_finished(),
        "stop must wait for the in-flight create"
    );
    assert_eq!(f.source.mutations().len(), 1);
    f.source.gate.release();
    let outcome = stopped
        .await
        .unwrap()
        .unwrap()
        .final_upload()
        .await
        .unwrap();
    assert!(outcome.uploaded);
    assert_eq!(
        f.source.mutations(),
        vec![
            Call::Create("User title".into(), "first".into()),
            Call::Update("latest".into())
        ]
    );
    let emitted = remaining(&mut events);
    assert_eq!(emitted.len(), 1);
    assert!(matches!(emitted[0], DraftSyncEvent::Created { .. }));
}

#[tokio::test(start_paused = true)]
async fn rate_limit_backoff_keeps_latest_content_and_finalization_bypasses_it() {
    let mut f = Fixture::new(
        "command::draft_sync::rate_limit_backoff_keeps_latest_content_and_finalization_bypasses_it",
    );
    f.source
        .failures
        .lock()
        .unwrap()
        .push_back(Failure::RateLimited);
    let (running, mut events) = f.start(true);
    f.edit("first");
    assert!(matches!(
        event(&mut events).await,
        DraftSyncEvent::Warning { .. }
    ));
    f.edit("latest");
    let outcome = running.stop().await.unwrap().final_upload().await.unwrap();
    assert!(outcome.uploaded);
    assert_eq!(
        f.source.mutations(),
        vec![
            Call::Create("User title".into(), "first".into()),
            Call::Create("User title".into(), "latest".into())
        ]
    );
    assert!(matches!(
        remaining(&mut events).as_slice(),
        [DraftSyncEvent::Created { .. }]
    ));
}

#[tokio::test(start_paused = true)]
async fn final_failure_retains_the_draft_and_a_reverted_seed_keeps_the_created_issue() {
    let mut f = Fixture::new("command::draft_sync::final_failure_retains_the_draft_and_a_reverted_seed_keeps_the_created_issue");
    f.source
        .failures
        .lock()
        .unwrap()
        .push_back(Failure::Transient);
    let (running, _) = f.start(false);
    f.edit("edited");
    assert!(matches!(
        running.stop().await.unwrap().final_upload().await,
        Err(DraftSyncError::Upload { .. })
    ));
    assert!(f.path.exists());

    let mut f = Fixture::new("command::draft_sync::final_failure_retains_the_draft_and_a_reverted_seed_keeps_the_created_issue_revert");
    let (running, mut events) = f.start(true);
    f.edit("published");
    assert!(matches!(
        event(&mut events).await,
        DraftSyncEvent::Created { .. }
    ));
    f.edit("seed\n");
    let outcome = running.stop().await.unwrap().final_upload().await.unwrap();
    assert!(!outcome.uploaded);
    assert_eq!(outcome.issue.unwrap().body, "published");
    assert_eq!(f.source.mutations().len(), 1);
    assert!(!f.path.exists());
}

fn session(sandbox: &TestSandbox) -> awman::data::session::Session {
    use awman::data::config::env::EnvSnapshot;
    use awman::data::session::{Session, SessionOpenOptions};
    let env = EnvSnapshot::from_full_env(
        sandbox
            .env()
            .iter()
            .map(|(key, value)| {
                (
                    key.to_string_lossy().into_owned(),
                    value.to_string_lossy().into_owned(),
                )
            })
            .collect(),
    );
    Session::open_at_directory_root(
        sandbox.work(),
        SessionOpenOptions {
            env: Some(env),
            ..Default::default()
        },
    )
    .unwrap()
}

#[test]
fn preparation_refuses_read_only_context_and_uses_the_actual_keyed_mount() {
    use awman::command::work_item::edit::prepare_draft_edit;
    use awman::command::work_item::resolver::WorkItemError;
    use awman::data::config::overlays::{
        CollectedOverlays, ContextOverlaySpec, ContextScope, OverlayPermission,
    };
    use awman::data::context::ContextKey;
    use awman::data::message::RecordingMessageSink;

    let sandbox = TestSandbox::for_test(TestCase::component("command::draft_sync::preparation_refuses_read_only_context_and_uses_the_actual_keyed_mount"));
    let session = session(&sandbox);
    let key = ContextKey::parse("team-service").unwrap();
    let mut collected = CollectedOverlays {
        context_overlays: vec![ContextOverlaySpec {
            key: Some(key.clone()),
            scope: ContextScope::Repo,
            permission: OverlayPermission::ReadOnly,
        }],
        ..Default::default()
    };
    let mut sink = RecordingMessageSink::new();
    assert!(matches!(
        prepare_draft_edit(&session, None, &mut collected, "raw body", &mut sink),
        Err(WorkItemError::ReadOnlyContext)
    ));
    assert!(sink.all().is_empty());
    collected.context_overlays[0].permission = OverlayPermission::ReadWrite;
    let prepared =
        prepare_draft_edit(&session, None, &mut collected, "raw body", &mut sink).unwrap();
    let resolver = ContextDirResolver::from_env(session.env()).unwrap();
    assert!(prepared
        .draft
        .paths()
        .host_path
        .starts_with(resolver.keyed_repo_dir(&key)));
    assert_eq!(collected.context_overlays.len(), 1);
    assert_eq!(prepared.seeded_body, "raw body");
    assert_eq!(
        awman::data::fs::work_item_draft::read_work_item_draft(&prepared.draft)
            .unwrap()
            .content,
        "raw body"
    );
    assert_eq!(sink.all().len(), 1);
    assert!(sink.all()[0]
        .text
        .contains(prepared.draft.paths().host_path.to_str().unwrap()));
    prepared.draft.remove().unwrap();
}

#[test]
fn preparation_rejects_config_read_only_and_unsupported_mounts_before_creating_a_draft() {
    use awman::command::work_item::edit::prepare_draft_edit;
    use awman::data::config::overlays::CollectedOverlays;
    use awman::data::message::RecordingMessageSink;
    for (config, global) in [
        (
            r#"{"overlays":["context(repo:rw)","context(repo:ro)"]}"#,
            false,
        ),
        (r#"{"runtime":{"kind":"sbx"}}"#, true),
    ] {
        let sandbox = TestSandbox::for_test(TestCase::component("command::draft_sync::preparation_rejects_config_read_only_and_unsupported_mounts_before_creating_a_draft"));
        let directory = if global {
            sandbox.awman_home()
        } else {
            sandbox.work().join(".awman")
        };
        std::fs::create_dir_all(&directory).unwrap();
        std::fs::write(directory.join("config.json"), config).unwrap();
        let session = session(&sandbox);
        let mut collected = CollectedOverlays::default();
        let mut sink = RecordingMessageSink::new();
        assert!(prepare_draft_edit(&session, None, &mut collected, "raw body", &mut sink).is_err());
        assert!(sink.all().is_empty());
        assert!(collected.context_overlays.is_empty());
    }
}

// ---------------------------------------------------------------------------
// Existing-issue updates (WI 0059): `DraftSyncMode::Update` under the paused
// clock. These sessions never create, and publish only the body.
// ---------------------------------------------------------------------------

fn only_updates(f: &Fixture) -> Vec<String> {
    f.source
        .mutations()
        .into_iter()
        .map(|call| match call {
            Call::Update(body) => body,
            other => panic!("an existing-issue edit must only update: {other:?}"),
        })
        .collect()
}

#[tokio::test(start_paused = true)]
async fn updates_publish_user_edits_after_the_quiet_period_and_never_create() {
    let mut f = Fixture::new(
        "command::draft_sync::updates_publish_user_edits_after_the_quiet_period_and_never_create",
    );
    let (running, mut events) = f.start(false);
    f.edit("first");
    assert_eq!(f.mutation().await, Call::Update("first".into()));
    f.edit("second");
    assert_eq!(f.mutation().await, Call::Update("second".into()));
    f.edit("final");
    let outcome = running.stop().await.unwrap().final_upload().await.unwrap();
    assert!(outcome.uploaded);
    let issue = outcome.issue.unwrap();
    assert_eq!(
        (issue.body.as_str(), issue.title.as_str()),
        ("final", "User title")
    );
    assert_eq!(only_updates(&f), ["first", "second", "final"]);
    // Updating an existing issue announces nothing new to open.
    assert!(!remaining(&mut events)
        .iter()
        .any(|e| matches!(e, DraftSyncEvent::Created { .. })));
    assert_eq!(f.source.remote.lock().unwrap().title, "User title");
    assert!(!f.path.exists());
}

#[tokio::test(start_paused = true)]
async fn unchanged_empty_and_whitespace_drafts_never_update() {
    for content in ["seed\n", "", " \n\t"] {
        let mut f =
            Fixture::new("command::draft_sync::unchanged_empty_and_whitespace_drafts_never_update");
        let (running, mut events) = f.start(false);
        f.edit(content);
        tokio::time::advance(Duration::from_secs(90)).await;
        let outcome = running.stop().await.unwrap().final_upload().await.unwrap();
        assert!(!outcome.uploaded, "{content:?}");
        assert!(f.source.mutations().is_empty(), "{content:?}");
        assert_eq!(f.source.remote.lock().unwrap().body, "seed\n");
        assert!(remaining(&mut events).is_empty());
        assert!(
            !f.path.exists(),
            "a draft with nothing to publish is cleaned up"
        );
    }
}

#[tokio::test(start_paused = true)]
async fn same_size_and_renamed_saves_are_detected_by_content_not_metadata() {
    // Same length and the original modification time restored.
    let mut f = Fixture::new(
        "command::draft_sync::same_size_and_renamed_saves_are_detected_by_content_not_metadata",
    );
    let (running, _events) = f.start(false);
    let modified = std::fs::metadata(&f.path).unwrap().modified().unwrap();
    f.edit("seeD\n");
    std::fs::File::options()
        .write(true)
        .open(&f.path)
        .unwrap()
        .set_modified(modified)
        .unwrap();
    assert_eq!(
        std::fs::metadata(&f.path).unwrap().len(),
        "seed\n".len() as u64
    );
    let outcome = running.stop().await.unwrap().final_upload().await.unwrap();
    assert!(outcome.uploaded);
    assert_eq!(only_updates(&f), ["seeD\n"]);

    // An editor's atomic save: write a sibling, rename it over the draft.
    let mut f = Fixture::new(
        "command::draft_sync::same_size_and_renamed_saves_are_detected_by_content_not_metadata",
    );
    let (running, _events) = f.start(false);
    let sibling = f.path.with_extension("swap");
    std::fs::write(&sibling, "renamed save\n").unwrap();
    std::fs::rename(&sibling, &f.path).unwrap();
    let outcome = running.stop().await.unwrap().final_upload().await.unwrap();
    assert!(outcome.uploaded);
    assert_eq!(only_updates(&f), ["renamed save\n"]);
    assert!(!f.path.exists());
}

#[tokio::test(start_paused = true)]
async fn a_draft_removed_and_restored_mid_run_still_publishes_the_restored_content() {
    let mut f = Fixture::new(
        "command::draft_sync::a_draft_removed_and_restored_mid_run_still_publishes_the_restored_content",
    );
    let (running, _events) = f.start(false);
    std::fs::remove_file(&f.path).unwrap();
    tokio::time::advance(Duration::from_secs(3)).await;
    f.edit("restored\n");
    let outcome = running.stop().await.unwrap().final_upload().await.unwrap();
    assert!(outcome.uploaded);
    assert_eq!(only_updates(&f), ["restored\n"]);
}

#[tokio::test(start_paused = true)]
async fn a_conflict_found_only_at_finalization_publishes_nothing_and_keeps_the_draft() {
    let mut f = Fixture::new(
        "command::draft_sync::a_conflict_found_only_at_finalization_publishes_nothing_and_keeps_the_draft",
    );
    let (running, _events) = f.start(false);
    f.source.remote.lock().unwrap().body = "someone else's edit".into();
    f.edit("my edit");
    let result = running.stop().await.unwrap().final_upload().await;
    assert!(matches!(
        result,
        Err(DraftSyncError::Paused {
            reason: SyncPauseReason::RemoteConflict,
            ..
        })
    ));
    assert!(f.source.mutations().is_empty());
    assert_eq!(f.source.remote.lock().unwrap().body, "someone else's edit");
    assert_eq!(std::fs::read_to_string(&f.path).unwrap(), "my edit");
}

#[tokio::test(start_paused = true)]
async fn a_conflict_after_a_periodic_update_stops_publishing_for_good() {
    let mut f = Fixture::new(
        "command::draft_sync::a_conflict_after_a_periodic_update_stops_publishing_for_good",
    );
    let (running, mut events) = f.start(false);
    f.edit("first");
    assert_eq!(f.mutation().await, Call::Update("first".into()));
    // `update` is recorded before the fake applies it; only change the
    // tracker once "first" is really there, or the fake overwrites the edit.
    tracker_holds(&f.source, "first").await;
    f.source.remote.lock().unwrap().body = "tracker edit".into();
    f.edit("second");
    assert!(
        matches!(event(&mut events).await, DraftSyncEvent::Warning { message } if message.contains("changed on the tracker"))
    );
    tokio::time::advance(Duration::from_secs(120)).await;
    f.edit("third");
    let result = running.stop().await.unwrap().final_upload().await;
    assert!(matches!(
        result,
        Err(DraftSyncError::Paused {
            reason: SyncPauseReason::RemoteConflict,
            ..
        })
    ));
    assert_eq!(only_updates(&f), ["first"]);
    assert_eq!(std::fs::read_to_string(&f.path).unwrap(), "third");
}

#[tokio::test(start_paused = true)]
async fn update_auth_and_permission_failures_pause_publishing_and_retain_the_draft() {
    for (failure, reason) in [
        (Failure::Auth, SyncPauseReason::Authentication),
        (Failure::Permission, SyncPauseReason::Permission),
    ] {
        let mut f = Fixture::new(
            "command::draft_sync::update_auth_and_permission_failures_pause_publishing_and_retain_the_draft",
        );
        f.source.failures.lock().unwrap().push_back(failure);
        let (running, mut events) = f.start(false);
        f.edit("edited");
        assert!(matches!(
            event(&mut events).await,
            DraftSyncEvent::Warning { .. }
        ));
        tokio::time::advance(Duration::from_secs(90)).await;
        f.edit("edited again");
        let result = running.stop().await.unwrap().final_upload().await;
        assert!(
            matches!(result, Err(DraftSyncError::Paused { reason: actual, .. }) if actual == reason),
            "{reason:?}"
        );
        assert_eq!(
            only_updates(&f),
            ["edited"],
            "never retried, not even at exit"
        );
        assert_eq!(std::fs::read_to_string(&f.path).unwrap(), "edited again");
    }
}

#[tokio::test(start_paused = true)]
async fn a_rate_limited_update_backs_off_and_finalization_still_publishes_the_latest() {
    let mut f = Fixture::new(
        "command::draft_sync::a_rate_limited_update_backs_off_and_finalization_still_publishes_the_latest",
    );
    f.source
        .failures
        .lock()
        .unwrap()
        .push_back(Failure::RateLimited);
    let (running, mut events) = f.start(false);
    f.edit("first");
    assert!(matches!(
        event(&mut events).await,
        DraftSyncEvent::Warning { .. }
    ));
    // Inside the rate-limit back-off nothing more is sent.
    f.edit("during back-off");
    tokio::time::advance(Duration::from_secs(30)).await;
    assert_eq!(only_updates(&f), ["first"]);
    f.edit("latest");
    let outcome = running.stop().await.unwrap().final_upload().await.unwrap();
    assert!(outcome.uploaded);
    assert_eq!(only_updates(&f), ["first", "latest"]);
    assert!(!f.path.exists());
}

#[tokio::test(start_paused = true)]
async fn only_one_update_is_in_flight_and_finalization_publishes_after_it_settles() {
    let mut f = Fixture::new(
        "command::draft_sync::only_one_update_is_in_flight_and_finalization_publishes_after_it_settles",
    );
    *f.source.block_once.lock().unwrap() = true;
    let (running, _events) = f.start(false);
    f.edit("a");
    assert_eq!(f.mutation().await, Call::Update("a".into()));
    f.edit("b");
    tokio::time::advance(Duration::from_secs(120)).await;
    assert_eq!(
        only_updates(&f),
        ["a"],
        "no second request while one is in flight"
    );
    let stopped = tokio::spawn(running.stop());
    tokio::task::yield_now().await;
    assert!(!stopped.is_finished(), "finalization waits for the writer");
    f.source.gate.release();
    let outcome = stopped
        .await
        .unwrap()
        .unwrap()
        .final_upload()
        .await
        .unwrap();
    assert!(outcome.uploaded);
    assert_eq!(only_updates(&f), ["a", "b"]);
    assert_eq!(f.source.remote.lock().unwrap().body, "b");
}

#[tokio::test(start_paused = true)]
async fn unsafe_draft_states_are_never_published_and_finalization_keeps_them() {
    use awman::data::fs::work_item_draft::MAX_WORK_ITEM_BYTES;
    for kind in ["directory", "invalid-utf8", "oversized"] {
        let mut f = Fixture::new(
            "command::draft_sync::unsafe_draft_states_are_never_published_and_finalization_keeps_them",
        );
        let (running, _events) = f.start(false);
        match kind {
            "directory" => {
                std::fs::remove_file(&f.path).unwrap();
                std::fs::create_dir(&f.path).unwrap();
            }
            "invalid-utf8" => std::fs::write(&f.path, [0xff, 0xfe, 0xfd]).unwrap(),
            _ => std::fs::write(&f.path, vec![b'x'; MAX_WORK_ITEM_BYTES as usize + 1]).unwrap(),
        }
        tokio::time::advance(Duration::from_secs(90)).await;
        let result = running.stop().await.unwrap().final_upload().await;
        assert!(
            matches!(result, Err(DraftSyncError::Read { .. })),
            "{kind}: {result:?}"
        );
        assert!(f.source.mutations().is_empty(), "{kind}");
        assert!(f.path.exists(), "{kind}: kept for recovery");
    }
}

#[tokio::test(start_paused = true)]
async fn a_failed_final_update_retains_the_draft_and_names_it() {
    for failure in [Failure::Transient, Failure::RateLimited, Failure::Auth] {
        let mut f = Fixture::new(
            "command::draft_sync::a_failed_final_update_retains_the_draft_and_names_it",
        );
        f.source.failures.lock().unwrap().push_back(failure);
        let (running, _events) = f.start(false);
        f.edit("edited");
        let error = running
            .stop()
            .await
            .unwrap()
            .final_upload()
            .await
            .unwrap_err();
        assert!(
            error.to_string().contains(&f.path.display().to_string()),
            "{error}"
        );
        assert!(!matches!(error, DraftSyncError::Read { .. }));
        assert_eq!(std::fs::read_to_string(&f.path).unwrap(), "edited");
        assert_eq!(f.source.remote.lock().unwrap().body, "seed\n");
    }
}

#[tokio::test(start_paused = true)]
async fn an_update_reverted_to_the_original_body_after_a_periodic_upload_is_published() {
    let mut f = Fixture::new(
        "command::draft_sync::an_update_reverted_to_the_original_body_after_a_periodic_upload_is_published",
    );
    let (running, _events) = f.start(false);
    f.edit("interim");
    assert_eq!(f.mutation().await, Call::Update("interim".into()));
    tracker_holds(&f.source, "interim").await;
    // Restore the issue's original body (the seed) and exit.
    f.edit("seed\n");
    let outcome = running.stop().await.unwrap().final_upload().await.unwrap();
    assert!(outcome.uploaded, "the revert must reach the tracker");
    assert_eq!(outcome.issue.unwrap().body, "seed\n");
    assert_eq!(only_updates(&f), ["interim", "seed\n"]);
    assert_eq!(f.source.remote.lock().unwrap().body, "seed\n");
    assert!(
        !f.path.exists(),
        "deleted only after the acknowledged update"
    );
}

/// Wait (off the paused runtime) until the fake tracker has applied `body`:
/// `update` is recorded before the fake writes it.
async fn tracker_holds(source: &Arc<FakeSource>, body: &'static str) {
    let source = Arc::clone(source);
    tokio::task::spawn_blocking(move || {
        awman_test_support::wait_for(
            "the fake tracker to apply the update",
            Duration::from_secs(15),
            || (source.remote.lock().unwrap().body == body).then_some(()),
        )
    })
    .await
    .unwrap();
}

mod linear_sync {
    use super::*;
    use crate::support::{
        self,
        linear::{self, LinearFake, Reply},
    };
    use awman::engine::issue::LinearIssueSource;
    use serde_json::json;

    const LIMIT: Duration = Duration::from_secs(15);
    struct LinearDraft {
        sandbox: TestSandbox,
        api: LinearFake,
        path: PathBuf,
        running: Option<RunningDraftSync>,
        events: UnboundedReceiver<DraftSyncEvent>,
    }

    impl LinearDraft {
        async fn start(id: &'static str) -> Self {
            Self::with_body(id, None).await
        }
        async fn with_body(id: &'static str, body: Option<&str>) -> Self {
            Self::with_initial_draft(id, body, None).await
        }
        async fn with_initial_draft(
            id: &'static str,
            body: Option<&str>,
            initial_draft: Option<&[u8]>,
        ) -> Self {
            let mut sandbox = support::sandbox(id);
            let api = LinearFake::start(&sandbox).await;
            api.configure(&mut sandbox);
            if let Some(body) = body {
                api.edit(linear::ISSUE_ID, |i| i.description = Some(body.into()));
            }
            let source = Arc::new(LinearIssueSource::new(
                &support::env_snapshot(&sandbox),
                None,
            ));
            let root = sandbox.work();
            let fetch = source.clone();
            let issue =
                tokio::task::spawn_blocking(move || fetch.fetch_issue(linear::IDENTIFIER, &root))
                    .await
                    .unwrap()
                    .unwrap();
            let resolver = ContextDirResolver::at_home(sandbox.awman_home());
            let paths = resolver.work_item_draft_paths(None, &sandbox.work(), uuid::Uuid::new_v4());
            let draft = WorkItemDraft::create(paths, &issue.body).unwrap();
            let path = draft.paths().host_path.clone();
            if let Some(bytes) = initial_draft {
                // Fault injection must be complete before the polling reader
                // starts; a concurrent rename can correctly refuse the old
                // descriptor's link count before it examines the new bytes.
                awman::data::fs::config_file::write_config_bytes_atomically(&path, bytes).unwrap();
            }
            let (running, events) = DraftSync::start(DraftSyncRequest {
                draft,
                seeded_body: issue.body.clone(),
                mode: DraftSyncMode::Update { issue },
                source,
                git_root: sandbox.work(),
            });
            Self {
                sandbox,
                api,
                path,
                running: Some(running),
                events,
            }
        }
        fn edit(&self, text: &str) {
            self.replace_draft(text.as_bytes());
        }
        fn replace_draft(&self, bytes: &[u8]) {
            // Retry/conflict tests need a complete editor save. Truncating the
            // live inode races the polling reader and correctly emits a read
            // warning before the upload warning that these tests assert.
            // Reuse the production writer's bounded Windows rename handling:
            // a reader may briefly prevent replacing the old destination.
            awman::data::fs::config_file::write_config_bytes_atomically(&self.path, bytes).unwrap();
        }
        fn updates(&self) -> usize {
            self.api
                .operations()
                .iter()
                .filter(|op| *op == "AwmanIssueUpdate")
                .count()
        }
        async fn wait_updates(&self, n: usize) {
            awman_test_support::wait_for_async("update request", LIMIT, || async {
                (self.updates() >= n).then_some(())
            })
            .await;
        }
        async fn warning(&mut self) -> String {
            match tokio::time::timeout(LIMIT, self.events.recv())
                .await
                .unwrap()
                .unwrap()
            {
                DraftSyncEvent::Warning { message } => {
                    self.sandbox.note("last_draft_warning", &message);
                    message
                }
                other => panic!("{other:?}"),
            }
        }
        async fn provider_warning(&mut self) -> String {
            tokio::time::timeout(LIMIT, async {
                loop {
                    let warning = self.warning().await;
                    // Read refusals during a real editor rename are a
                    // separate boundary, asserted explicitly below. Record
                    // them while awaiting the provider response, with one
                    // overall deadline and no retry of the upload operation.
                    if warning.starts_with("Skipping draft read:") {
                        self.sandbox.note("transient draft read", &warning);
                        continue;
                    }
                    break warning;
                }
            })
            .await
            .expect("provider response after a stable draft read")
        }
        async fn finish(self) {
            assert!(self.running.is_none(), "settle sync before closing tracker");
            drop(self.api);
            tokio::task::spawn_blocking(move || self.sandbox.finish())
                .await
                .unwrap();
        }
    }

    fn returned_update(description: &str) -> serde_json::Value {
        json!({"data":{"issueUpdate":{"success":true,"issue":{
            "id":linear::ISSUE_ID,"identifier":linear::IDENTIFIER,"title":"Fix the widget",
            "description":description,"url":"https://linear.app/acme/issue/ENG-123/some-title",
            "team":{"id":linear::TEAM_ID,"key":linear::TEAM_KEY,"name":linear::TEAM_NAME}
        }}}})
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn rejected_read_warns_before_upload_and_atomic_save_resumes_sync() {
        let mut f = LinearDraft::with_initial_draft("command::draft_sync::linear_sync::rejected_read_warns_before_upload_and_atomic_save_resumes_sync", None, Some(&[0xff])).await;
        f.api.script(
            "AwmanIssueUpdate",
            Reply::WithHeaders(429, vec![("Retry-After".into(), "2".into())], json!({})),
        );
        let warning = f.warning().await;
        assert!(warning.contains("not valid UTF-8"), "{warning}");
        assert_eq!(f.updates(), 0, "an unsafe read never reaches the provider");
        #[cfg(unix)]
        {
            let alias = f.path.with_extension("fixture-hardlink");
            std::fs::hard_link(&f.path, &alias).unwrap();
            let warning = f.warning().await;
            assert!(warning.contains("more than one hard link"), "{warning}");
            assert_eq!(f.updates(), 0, "a linked draft never reaches the provider");
            std::fs::remove_file(alias).unwrap();
        }
        f.edit("Complete saved version");
        let warning = f.provider_warning().await;
        assert!(warning.contains("rate limit"), "{warning}");
        assert_eq!(f.updates(), 1);
        let outcome = f
            .running
            .take()
            .unwrap()
            .stop()
            .await
            .unwrap()
            .final_upload()
            .await
            .unwrap();
        assert!(outcome.uploaded);
        assert_eq!(outcome.issue.unwrap().body, "Complete saved version");
        assert_eq!(f.updates(), 2);
        assert!(!f.path.exists());
        f.finish().await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn provider_normalization_and_sent_markdown_are_both_valid_conflict_baselines() {
        for remote in ["* item\n", "- item\n"] {
            let mut f = LinearDraft::start("command::draft_sync::linear_sync::provider_normalization_and_sent_markdown_are_both_valid_conflict_baselines").await;
            // Linear can render a list with a different marker from the sent Markdown.
            f.api.script(
                "AwmanIssueUpdate",
                Reply::Json(200, returned_update("* item\n")),
            );
            f.edit("- item\n");
            f.wait_updates(1).await;
            let stopped = f.running.take().unwrap().stop().await.unwrap();
            f.api.edit(linear::ISSUE_ID, |issue| {
                issue.description = Some(remote.into())
            });
            f.edit("Latest Markdown 🦀\n");
            let result = stopped.final_upload().await.unwrap();
            assert_eq!(
                result.issue.unwrap().body,
                "Latest Markdown 🦀\n",
                "summary uses sent text"
            );
            assert_eq!(f.updates(), 2, "format normalization is not a conflict");
            assert!(!f.path.exists());
            f.finish().await;
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn inflight_linear_update_settles_before_final_upload_of_the_latest_version() {
        let mut f = LinearDraft::start("command::draft_sync::linear_sync::inflight_linear_update_settles_before_final_upload_of_the_latest_version").await;
        f.api.script(
            "AwmanIssueUpdate",
            Reply::Delayed(Duration::from_millis(800)),
        );
        f.edit("Live request");
        f.wait_updates(1).await;
        f.edit("Latest during request");
        let mut stop = tokio::spawn(f.running.take().unwrap().stop());
        assert!(
            tokio::time::timeout(Duration::from_millis(100), &mut stop)
                .await
                .is_err(),
            "stop must settle the provider response"
        );
        assert_eq!(f.updates(), 1, "one mutation in flight");
        let stopped = tokio::time::timeout(LIMIT, stop)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        stopped.final_upload().await.unwrap();
        assert_eq!(f.updates(), 2);
        let sent: Vec<_> = f
            .api
            .requests()
            .into_iter()
            .filter(|r| r.operation == "AwmanIssueUpdate")
            .map(|r| r.variables)
            .collect();
        assert_eq!(
            sent,
            [
                json!({"id":linear::ISSUE_ID,"input":{"description":"Live request"}}),
                json!({"id":linear::ISSUE_ID,"input":{"description":"Latest during request"}})
            ]
        );
        assert_eq!(
            f.api
                .issue(linear::ISSUE_ID)
                .unwrap()
                .description
                .as_deref(),
            Some("Latest during request")
        );
        assert!(!f.path.exists());
        f.finish().await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn retry_after_delay_and_final_retry_recheck_remote_for_conflicts() {
        let mut f = LinearDraft::start("command::draft_sync::linear_sync::retry_after_delay_and_final_retry_recheck_remote_for_conflicts").await;
        f.api.script(
            "AwmanIssueUpdate",
            Reply::WithHeaders(429, vec![("Retry-After".into(), "2".into())], json!({})),
        );
        f.api
            .script("AwmanIssueUpdate", Reply::Json(503, json!({})));
        f.edit("First version");
        let warning = f.provider_warning().await;
        assert!(warning.contains("rate limit"), "{warning}");
        let limited_at = f.api.requests().last().unwrap().observed_at;
        f.edit("Newest version");
        assert_eq!(f.updates(), 1, "no immediate retry or loop");
        f.wait_updates(2).await;
        let updates: Vec<_> = f
            .api
            .requests()
            .into_iter()
            .filter(|request| request.operation == "AwmanIssueUpdate")
            .collect();
        assert!(
            updates[1].observed_at.duration_since(limited_at) >= Duration::from_secs(2),
            "the actual retry request must respect Retry-After even if warning delivery is delayed"
        );
        // The final upload bypasses delay but still fetches and checks the remote.
        f.api.edit(linear::ISSUE_ID, |issue| {
            issue.description = Some("Competing edit during retry".into())
        });
        let outcome = f
            .running
            .take()
            .unwrap()
            .stop()
            .await
            .unwrap()
            .final_upload()
            .await;
        assert!(matches!(
            outcome,
            Err(DraftSyncError::Paused {
                reason: SyncPauseReason::RemoteConflict,
                ..
            })
        ));
        assert_eq!(
            f.updates(),
            2,
            "retry cannot overwrite a competing description"
        );
        assert_eq!(std::fs::read_to_string(&f.path).unwrap(), "Newest version");
        f.finish().await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_temporary_linear_failure_retries_and_finalizes_successfully() {
        let mut f = LinearDraft::start("command::draft_sync::linear_sync::a_temporary_linear_failure_retries_and_finalizes_successfully").await;
        f.api
            .script("AwmanIssueUpdate", Reply::Json(503, json!({})));
        f.edit("Retry me");
        assert!(f.provider_warning().await.contains("Draft upload failed"));
        f.wait_updates(2).await;
        let outcome = f
            .running
            .take()
            .unwrap()
            .stop()
            .await
            .unwrap()
            .final_upload()
            .await
            .unwrap();
        assert_eq!(outcome.issue.unwrap().body, "Retry me");
        assert_eq!(f.updates(), 2);
        let reads = f
            .api
            .operations()
            .into_iter()
            .filter(|op| op == "AwmanIssue")
            .count();
        assert_eq!(
            reads, 3,
            "initial resolution and one conflict check per attempt"
        );
        assert!(!f.path.exists());
        f.finish().await;
    }
    #[tokio::test(flavor = "multi_thread")]
    async fn omitted_description_never_overwrites_a_competing_empty_baseline_edit() {
        let mut f = LinearDraft::with_body("command::draft_sync::linear_sync::omitted_description_never_overwrites_a_competing_empty_baseline_edit", Some("")).await;
        f.api.edit(linear::ISSUE_ID, |i| {
            i.description = Some("COMPETING REMOTE EDIT".into())
        });
        let mut data = returned_update("")["data"]["issueUpdate"]["issue"].clone();
        data.as_object_mut().unwrap().remove("description");
        for _ in 0..3 {
            f.api.script("AwmanIssue", Reply::Json(200, json!({"data":{"organization":{"id":linear::WORKSPACE_ID,"urlKey":"acme"},"issue":data}})));
        }
        f.edit("my next edit");
        let result = f
            .running
            .take()
            .unwrap()
            .stop()
            .await
            .unwrap()
            .final_upload()
            .await;
        assert!(result
            .unwrap_err()
            .to_string()
            .contains("malformed GraphQL response"));
        assert!(f
            .provider_warning()
            .await
            .contains("malformed GraphQL response"));
        assert_eq!(f.updates(), 0);
        assert_eq!(
            f.api
                .issue(linear::ISSUE_ID)
                .unwrap()
                .description
                .as_deref(),
            Some("COMPETING REMOTE EDIT")
        );
        assert_eq!(std::fs::read_to_string(&f.path).unwrap(), "my next edit");
        f.finish().await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn final_upload_honors_the_live_retry_after_before_any_request() {
        let mut f = LinearDraft::start("command::draft_sync::linear_sync::final_upload_honors_the_live_retry_after_before_any_request").await;
        f.api.script(
            "AwmanIssueUpdate",
            Reply::WithHeaders(
                429,
                vec![("Retry-After".into(), "2".into())],
                json!({"errors":[{"extensions":{"code":"RATELIMITED"}}]}),
            ),
        );
        f.edit("Rate limited live edit");
        assert!(f.provider_warning().await.contains("Draft upload failed"));
        let stopped = f.running.take().unwrap().stop().await.unwrap();
        f.edit("Latest final version");
        let before = f.api.requests().len();
        let limited_at = f.api.requests().last().unwrap().observed_at;
        let outcome = stopped.final_upload().await.unwrap();
        let requests = f.api.requests();
        assert_eq!(requests[before].operation, "AwmanIssue");
        assert!(
            requests[before].observed_at.duration_since(limited_at) >= Duration::from_secs(2),
            "even the conflict query must respect Retry-After"
        );
        assert_eq!(outcome.issue.unwrap().body, "Latest final version");
        assert_eq!(f.updates(), 2);
        assert!(!f.path.exists());
        f.finish().await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn final_rate_limits_exhaust_a_bounded_budget_and_name_the_wait() {
        let mut f = LinearDraft::start("command::draft_sync::linear_sync::final_rate_limits_exhaust_a_bounded_budget_and_name_the_wait").await;
        for _ in 0..3 {
            f.api.script(
                "AwmanIssueUpdate",
                Reply::WithHeaders(429, vec![("Retry-After".into(), "1".into())], json!({})),
            );
        }
        f.edit("Retain this");
        let error = f
            .running
            .take()
            .unwrap()
            .stop()
            .await
            .unwrap()
            .final_upload()
            .await
            .unwrap_err();
        let message = error.to_string();
        assert!(
            message.contains("retry in") && message.contains("3 attempts"),
            "{message}"
        );
        assert!(message.contains(f.path.to_str().unwrap()));
        assert_eq!(f.updates(), 3);
        assert_eq!(std::fs::read_to_string(&f.path).unwrap(), "Retain this");
        f.finish().await;
    }
    #[tokio::test(flavor = "multi_thread")]
    async fn a_transient_final_failure_retries_with_a_fresh_conflict_check() {
        let mut f = LinearDraft::start("command::draft_sync::linear_sync::a_transient_final_failure_retries_with_a_fresh_conflict_check").await;
        f.api
            .script("AwmanIssueUpdate", Reply::Json(503, json!({})));
        f.edit("Final body");
        let outcome = f
            .running
            .take()
            .unwrap()
            .stop()
            .await
            .unwrap()
            .final_upload()
            .await
            .unwrap();
        assert_eq!(outcome.issue.unwrap().body, "Final body");
        assert_eq!(
            f.api.operations(),
            [
                "AwmanIssue",
                "AwmanIssue",
                "AwmanIssueUpdate",
                "AwmanIssue",
                "AwmanIssueUpdate"
            ]
        );
        assert!(!f.path.exists());
        f.finish().await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_long_final_retry_delay_is_reported_without_early_requests() {
        let mut f = LinearDraft::start("command::draft_sync::linear_sync::a_long_final_retry_delay_is_reported_without_early_requests").await;
        f.api.script(
            "AwmanIssueUpdate",
            Reply::WithHeaders(429, vec![("Retry-After".into(), "120".into())], json!({})),
        );
        f.edit("Keep this draft");
        let started = std::time::Instant::now();
        let error = f
            .running
            .take()
            .unwrap()
            .stop()
            .await
            .unwrap()
            .final_upload()
            .await
            .unwrap_err();
        let message = error.to_string();
        assert!(
            message.contains("wait exceeds 60 seconds") && message.contains("retry in"),
            "{message}"
        );
        assert!(started.elapsed() < Duration::from_secs(5));
        assert_eq!(f.updates(), 1);
        assert_eq!(std::fs::read_to_string(&f.path).unwrap(), "Keep this draft");
        f.finish().await;
    }
}
