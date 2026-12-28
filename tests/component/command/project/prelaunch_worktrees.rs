//! Cleanup of attempt-owned worktrees after a prelaunch failure (WI 0118).
//!
//! Sandboxes are named `command::project::prelaunch_worktrees::<test name>`.
//!
//! The production chat, `exec prompt` and `exec workflow` commands run against
//! two private repositories and a runtime that fails late: after every
//! worktree exists and before a container owns them.
use super::chat_exec;
use super::launch_plan::{fixture, Fixture};
use awman::{
    command::{
        commands::{
            api_server::event_bus::EventBus,
            chat::ChatCommand,
            exec_prompt::{ExecPromptCommand, ExecPromptCommandFlags},
            exec_workflow::{ExecWorkflowCommand, ExecWorkflowCommandFlags},
            worktree_lifecycle::ExistingWorktreeDecision,
            Command,
        },
        dispatch::{catalogue::SessionWorktreeTarget, Engines},
        error::CommandError,
    },
    data::{
        config::{flags::PrerequisiteFlags, ConfigOverrides, LaunchMode},
        message::RecordingMessageSink,
        project::worktree_guard::WorktreeAdoptions,
        session::{AgentHandle, Session},
        worker::lease_images::LeaseImageBinding,
    },
    engine::{
        agent::AgentEngine,
        agent_runtime::{
            AgentInstance, AgentRuntimeEngine, AgentStats, Capabilities, ImageAcquisition,
        },
        container::{options::ResolvedContainerOptions, runtime::ImageMetadata, BuildRequest},
        error::EngineError,
        git::GitEngine,
        overlay::OverlayEngine,
    },
    frontend::api::command_frontend::ApiDispatchFrontend,
};
use awman_test_support::TestSandbox;
use std::{
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc, Mutex,
    },
};

/// The checkouts a launch would have mounted, as seen by the failing runtime.
struct Checkouts {
    api: PathBuf,
    web: PathBuf,
}

type LateFault = Box<dyn Fn(&Checkouts) + Send + Sync>;

/// Holds image preparation: the first image lookup cancels the invocation
/// and then blocks until the test releases it, so a launch that waits for
/// image readiness instead of its cancel would not return.
struct ImageGate {
    cancel: tokio_util::sync::CancellationToken,
    /// Whether the test released the lookups, and how many are held now.
    state: Mutex<(bool, usize)>,
    release: std::sync::Condvar,
}

impl ImageGate {
    fn new(cancel: tokio_util::sync::CancellationToken) -> Self {
        Self {
            cancel,
            state: Mutex::new((false, 0)),
            release: std::sync::Condvar::new(),
        }
    }
    /// Cancel, then wait (bounded) for the test to release the lookup.
    fn hold(&self) {
        self.cancel.cancel();
        let mut state = self.state.lock().unwrap();
        state.1 += 1;
        let (mut state, _) = self
            .release
            .wait_timeout_while(state, std::time::Duration::from_secs(30), |state| !state.0)
            .unwrap();
        state.1 -= 1;
    }
    /// Release every held lookup; whether one was still being held.
    fn release(&self) -> bool {
        let mut state = self.state.lock().unwrap();
        state.0 = true;
        self.release.notify_all();
        state.1 > 0
    }
}

/// Holds a build that succeeds (WI 0142 §2): the build blocks until the test
/// releases it, so the test can cancel the invocation while it is held. The
/// instance it returns counts whether a transport started it and whether it
/// was disposed.
#[derive(Default)]
struct BuildHold {
    /// (held, released)
    state: Mutex<(bool, bool)>,
    changed: std::sync::Condvar,
    started: AtomicUsize,
    disposed: AtomicUsize,
}

impl BuildHold {
    /// Called on the build's blocking thread: announce, then wait (bounded)
    /// for the release.
    fn hold(&self) {
        let mut state = self.state.lock().unwrap();
        state.0 = true;
        self.changed.notify_all();
        let _ = self
            .changed
            .wait_timeout_while(state, std::time::Duration::from_secs(30), |s| !s.1)
            .unwrap();
    }
    /// Whether a build is held (waits, bounded, for one to be).
    fn wait_held(&self) -> bool {
        let state = self.state.lock().unwrap();
        let (state, _) = self
            .changed
            .wait_timeout_while(state, std::time::Duration::from_secs(30), |s| !s.0)
            .unwrap();
        state.0
    }
    fn release(&self) {
        self.state.lock().unwrap().1 = true;
        self.changed.notify_all();
    }
    fn counts(&self) -> (usize, usize) {
        (
            self.started.load(Ordering::SeqCst),
            self.disposed.load(Ordering::SeqCst),
        )
    }
}

/// The built, unstarted instance a held build returns.
struct HeldInstance(Arc<BuildHold>);

impl AgentInstance for HeldInstance {
    fn handle_preview(&self) -> awman::engine::agent_runtime::AgentHandlePreview {
        awman::engine::agent_runtime::AgentHandlePreview {
            id: "held".into(),
            name: "held".into(),
            image: "held".into(),
        }
    }
    fn run_with_frontend(
        self: Box<Self>,
        _: Box<dyn awman::engine::agent_runtime::AgentFrontend>,
    ) -> Result<awman::engine::agent_runtime::AgentExecution, EngineError> {
        self.0.started.fetch_add(1, Ordering::SeqCst);
        Err(EngineError::Other(
            "a cancelled launch started its agent".into(),
        ))
    }
}

impl Drop for HeldInstance {
    fn drop(&mut self) {
        self.0.disposed.fetch_add(1, Ordering::SeqCst);
    }
}

/// Fails at the last prelaunch stage (building the instance), or earlier at
/// image inspection, after running an optional fault against the checkouts.
struct FailingRuntime {
    capabilities: Capabilities,
    images_fail: bool,
    image_gate: Option<Arc<ImageGate>>,
    image_fault: Mutex<Option<Box<dyn FnOnce() + Send>>>,
    fault: Option<LateFault>,
    build_hold: Option<Arc<BuildHold>>,
    /// Image lookups (`image_exists`, `inspect_image`): image preparation.
    image_lookups: AtomicUsize,
    builds: AtomicUsize,
    seen: Mutex<Option<(PathBuf, PathBuf)>>,
}

impl FailingRuntime {
    fn new() -> Self {
        Self {
            capabilities: Capabilities {
                image_acquisition: ImageAcquisition::Build,
                per_launch_vm_settings: false,
            },
            images_fail: false,
            image_gate: None,
            image_fault: Mutex::new(None),
            fault: None,
            build_hold: None,
            image_lookups: AtomicUsize::new(0),
            builds: AtomicUsize::new(0),
            seen: Mutex::new(None),
        }
    }
    fn with_fault(fault: impl Fn(&Checkouts) + Send + Sync + 'static) -> Self {
        Self {
            fault: Some(Box::new(fault)),
            ..Self::new()
        }
    }
    fn seen(&self) -> Checkouts {
        let (api, web) = self.seen.lock().unwrap().clone().expect("a late launch");
        Checkouts { api, web }
    }
    fn mounted(options: &ResolvedContainerOptions, guest: &str) -> PathBuf {
        options
            .overlays
            .iter()
            .find(|m| m.container_path == Path::new(guest))
            .unwrap_or_else(|| panic!("{guest} is not mounted"))
            .host_path
            .clone()
    }
}

impl AgentRuntimeEngine for FailingRuntime {
    fn protected_git_view(&self) -> bool {
        true
    }
    fn probe_agent_cli_version(
        &self,
        _: &str,
        _: &awman::engine::agent::definition::CliMajorRequirement,
    ) -> awman::engine::container::agent_version::CliVersionStatus {
        awman::engine::container::agent_version::CliVersionStatus::Unknown {
            reason: "test runtime".into(),
        }
    }
    fn remove_agent_checked(
        &self,
        handle: &awman::data::session::AgentHandle,
        execution: &str,
    ) -> Result<(), awman::engine::error::EngineError> {
        let _ = (handle, execution);
        Err(awman::engine::error::EngineError::NotImplemented(
            "identity-checked agent removal",
        ))
    }
    fn import_image_in(
        &self,
        request: &awman::engine::agent_runtime::ImageImportRequest,
        env: &awman::data::config::env::EnvSnapshot,
        sink: &mut dyn awman::data::message::UserMessageSink,
        cancel: &awman::engine::oci::CancelToken,
    ) -> Result<awman::engine::agent_runtime::ImportedImage, awman::engine::error::EngineError>
    {
        let _ = env;
        self.import_image_cancellable(request, sink, cancel)
    }
    fn runtime_name(&self) -> &'static str {
        "failing"
    }
    fn display_name(&self) -> &'static str {
        "failing"
    }
    fn capabilities(&self) -> &Capabilities {
        &self.capabilities
    }
    fn is_available(&self) -> bool {
        true
    }
    fn image_exists(&self, _: &str) -> Result<bool, EngineError> {
        self.image_lookups.fetch_add(1, Ordering::SeqCst);
        if let Some(fault) = self.image_fault.lock().unwrap().take() {
            fault();
        }
        if let Some(gate) = &self.image_gate {
            gate.hold();
        }
        if self.images_fail {
            return Err(EngineError::Other("injected image failure".into()));
        }
        Ok(true)
    }
    fn image_home_dir(&self, _: &str) -> Result<Option<String>, EngineError> {
        Ok(Some("/home/awman".into()))
    }
    fn inspect_image(&self, _: &str) -> Result<Option<ImageMetadata>, EngineError> {
        self.image_lookups.fetch_add(1, Ordering::SeqCst);
        if let Some(fault) = self.image_fault.lock().unwrap().take() {
            fault();
        }
        if let Some(gate) = &self.image_gate {
            gate.hold();
        }
        if self.images_fail {
            return Err(EngineError::Other("injected image failure".into()));
        }
        Ok(Some(ImageMetadata {
            id: format!("sha256:{}", "a".repeat(64)),
            manifest_digest: None,
            tags: vec![],
            labels: Default::default(),
            size_bytes: 0,
        }))
    }
    fn build_image(&self, _: &BuildRequest, _: &mut dyn FnMut(&str)) -> Result<(), EngineError> {
        Err(EngineError::Other("injected image failure".into()))
    }
    fn build(
        &self,
        options: awman::engine::container::options::ResolvedContainerOptions,
    ) -> Result<Box<dyn AgentInstance>, EngineError> {
        if let Some(hold) = &self.build_hold {
            self.builds.fetch_add(1, Ordering::SeqCst);
            hold.hold();
            return Ok(Box::new(HeldInstance(hold.clone())));
        }
        let checkouts = Checkouts {
            api: Self::mounted(&options, "/workspace/repos/api"),
            web: Self::mounted(&options, "/workspace/repos/web"),
        };
        self.builds.fetch_add(1, Ordering::SeqCst);
        *self.seen.lock().unwrap() = Some((checkouts.api.clone(), checkouts.web.clone()));
        if let Some(fault) = &self.fault {
            fault(&checkouts);
        }
        Err(EngineError::Other("injected launch failure".into()))
    }
    fn list_running(&self, _: &Session) -> Result<Vec<AgentHandle>, EngineError> {
        Ok(vec![])
    }
    fn list_running_all(&self) -> Result<Vec<AgentHandle>, EngineError> {
        Ok(vec![])
    }
    fn list_running_with_name_prefix(&self, _: &str) -> Result<Vec<AgentHandle>, EngineError> {
        Ok(vec![])
    }
    fn list_all_with_name_prefix(&self, _: &str) -> Result<Vec<AgentHandle>, EngineError> {
        Ok(vec![])
    }
    fn list_all_with_label(&self, _: &str, _: &str) -> Result<Vec<AgentHandle>, EngineError> {
        Ok(vec![])
    }
    fn stats(&self, _: &AgentHandle) -> Result<AgentStats, EngineError> {
        unreachable!()
    }
    fn stop(
        &self,
        _: &AgentHandle,
        _: &awman::engine::agent_runtime::StopRequest,
    ) -> Result<awman::engine::agent_runtime::StopOutcome, EngineError> {
        Ok(awman::engine::agent_runtime::StopOutcome::Gone)
    }
    fn attach(&self, _: &AgentHandle) -> Result<Box<dyn AgentInstance>, EngineError> {
        unreachable!()
    }
}

/// A project whose images this launch still has to prepare.
fn unprepared_project(s: &TestSandbox) -> Fixture {
    let mut f = fixture(s, true, false);
    f.session
        .add_overrides(ConfigOverrides::new(vec![(
            "agents.auth.refresh.enabled".into(),
            serde_json::json!(false),
        )]))
        .unwrap();
    f
}

fn project(s: &TestSandbox) -> Fixture {
    let mut f = unprepared_project(s);
    f.session.set_lease_images(LeaseImageBinding {
        project: format!("sha256:{}", "b".repeat(64)),
        agents: [("codex".into(), format!("sha256:{}", "a".repeat(64)))].into(),
    });
    f
}

fn engines(s: &TestSandbox, f: &Fixture, runtime: Arc<FailingRuntime>) -> Engines {
    let mut engines = chat_exec::engines(s, &f.session, Arc::new(chat_exec::Runtime::new()));
    engines.agent_engine = Arc::new(AgentEngine::new(
        Arc::clone(&engines.overlay_engine) as Arc<OverlayEngine>,
        runtime.clone(),
    ));
    engines.runtime = runtime;
    engines
}

fn root(f: &Fixture, binding: usize) -> PathBuf {
    f.pin.bindings[binding].host_root.clone()
}

/// Linked worktrees of one binding (the main checkout excluded).
fn linked(git: &GitEngine, f: &Fixture, binding: usize) -> usize {
    git.list_worktrees(&root(f, binding)).unwrap().len() - 1
}

fn branches(git: &GitEngine, f: &Fixture, binding: usize) -> Vec<String> {
    git.list_worktree_entries(&root(f, binding))
        .unwrap()
        .into_iter()
        .filter_map(|entry| entry.branch)
        .collect()
}

fn prompt_flags(target: SessionWorktreeTarget) -> ExecPromptCommandFlags {
    ExecPromptCommandFlags {
        prompt: Some("change both repositories".into()),
        work_item: None,
        session: awman::command::launch::SessionLaunchFlags {
            non_interactive: true,
            plan: false,
            allow_docker: false,
            yolo: Default::default(),
            auto: Default::default(),
            agent: Some("codex".into()),
            model: None,
            launch_mode: None,
            overlay: vec![],
            agent_flags: None,
            session_worktree: Some(target),
            automation: None,
            ..Default::default()
        },
        ..Default::default()
    }
}

fn topic() -> SessionWorktreeTarget {
    SessionWorktreeTarget::Branch("topic".into())
}

/// Run `chat --branch topic`, returning its error and everything it reported.
async fn run_chat(
    f: &Fixture,
    engines: Engines,
    configure: impl FnOnce(&mut awman::command::launch::SessionLaunchFlags),
) -> (CommandError, String) {
    let mut flags = chat_exec::flags();
    flags.overlay = vec![];
    flags.session_worktree = Some(topic());
    configure(&mut flags);
    let bus = EventBus::new(1024);
    let mut log = bus.subscribe_log();
    let frontend = ApiDispatchFrontend::new("chat", &[], bus.sender());
    let error = ChatCommand::new(flags, engines, f.session.clone())
        .run_with_frontend(Box::new(frontend))
        .await
        .unwrap_err();
    (error, drain(&mut log))
}

fn drain<T: serde::Serialize>(log: &mut tokio::sync::mpsc::UnboundedReceiver<T>) -> String {
    let mut output = String::new();
    while let Ok(event) = log.try_recv() {
        output.push_str(&serde_json::to_string(&event).unwrap());
        output.push('\n');
    }
    output
}

fn removed(path: &Path) -> String {
    format!("removed the unused worktree {}", path.display())
}

fn kept(path: &Path) -> String {
    format!("kept worktree {}", path.display())
}

/// The line that names `needle`, so a reason is tied to its path.
fn line<'a>(output: &'a str, needle: &str) -> &'a str {
    output
        .lines()
        .find(|l| l.contains(needle))
        .unwrap_or_else(|| panic!("no report containing {needle:?} in:\n{output}"))
}

#[tokio::test]
async fn chat_late_launch_failure_removes_only_this_attempts_unused_worktrees() {
    let s = crate::support::sandbox(
        "command::project::prelaunch_worktrees::chat_late_launch_failure_removes_only_this_attempts_unused_worktrees",
    );
    let f = project(&s);
    let git = GitEngine::with_env(f.env.clone());
    // A worktree and branch that exist before the launch are not part of it.
    let mut sink = RecordingMessageSink::default();
    let other = s.work().join("unrelated");
    git.create_worktree_logged(&root(&f, 1), &other, "unrelated", &mut sink)
        .unwrap();
    let runtime = Arc::new(FailingRuntime::new());

    let (error, output) = run_chat(&f, engines(&s, &f, runtime.clone()), |_| {}).await;

    assert!(
        error.to_string().contains("injected launch failure"),
        "{error}"
    );
    let seen = runtime.seen();
    assert_ne!(seen.api, root(&f, 0));
    assert_ne!(seen.web, root(&f, 1));
    for path in [&seen.api, &seen.web] {
        assert!(!path.exists(), "{}", path.display());
        assert!(output.contains(&removed(path)), "{output}");
    }
    // The branches this attempt created went with their worktrees.
    assert_eq!(linked(&git, &f, 0), 0);
    assert_eq!(linked(&git, &f, 1), 1);
    assert!(!git.branch_exists(&root(&f, 0), "topic"));
    let allocations =
        awman::data::checkout_allocation::CheckoutAllocationStore::from_env(&f.env).unwrap();
    for binding in &f.pin.bindings {
        let mut files = std::fs::read_dir(allocations.repo_dir(&binding.host_root)).unwrap();
        assert!(
            files.all(|entry| entry
                .unwrap()
                .path()
                .extension()
                .is_none_or(|ext| ext != "json")),
            "unused checkouts must also release their allocation records"
        );
    }
    assert!(other.join("package.json").is_file());
    assert!(git.branch_exists(&root(&f, 1), "unrelated"));
    assert!(!output.contains(&other.display().to_string()), "{output}");
}

#[tokio::test]
async fn exec_prompt_image_failure_keeps_a_preexisting_worktree_and_names_it() {
    let s = crate::support::sandbox(
        "command::project::prelaunch_worktrees::exec_prompt_image_failure_keeps_a_preexisting_worktree_and_names_it",
    );
    let f = unprepared_project(&s);
    let git = GitEngine::with_env(f.env.clone());
    let mut sink = RecordingMessageSink::default();
    let mine = s.work().join("mine");
    git.create_worktree_logged(&root(&f, 0), &mine, "topic", &mut sink)
        .unwrap();
    let mine = mine.canonicalize().unwrap();
    let runtime = Arc::new(FailingRuntime {
        images_fail: true,
        ..FailingRuntime::new()
    });
    let bus = EventBus::new(1024);
    let mut log = bus.subscribe_log();
    let frontend = ApiDispatchFrontend::new("exec prompt", &[], bus.sender());

    let error = ExecPromptCommand::new(
        prompt_flags(topic()),
        engines(&s, &f, runtime.clone()),
        f.session.clone(),
    )
    .run_with_frontend(Box::new(frontend))
    .await
    .unwrap_err();
    let output = drain(&mut log);

    assert!(
        error.to_string().contains("injected image failure"),
        "{error}\n{output}"
    );
    assert_eq!(runtime.builds.load(Ordering::SeqCst), 0);
    assert!(mine.join("src/lib.rs").is_file());
    assert!(line(&output, &kept(&mine)).contains("existed before this launch"));
    assert_eq!(linked(&git, &f, 0), 1);
    assert!(git.branch_exists(&root(&f, 0), "topic"));
    // The secondary this attempt added is gone, with its branch.
    assert_eq!(linked(&git, &f, 1), 0);
    assert!(output.contains("removed the unused worktree"), "{output}");
    assert_eq!(branches(&git, &f, 1).len(), 1);
}

#[tokio::test]
async fn changed_worktrees_survive_a_late_failure_and_are_named() {
    let s = crate::support::sandbox(
        "command::project::prelaunch_worktrees::changed_worktrees_survive_a_late_failure_and_are_named",
    );
    let f = project(&s);
    let git = GitEngine::with_env(f.env.clone());
    let committer = GitEngine::with_env(f.env.clone());
    // Before the failure, the primary gains a commit and the secondary a file.
    let runtime = Arc::new(FailingRuntime::with_fault(move |checkouts| {
        let mut sink = RecordingMessageSink::default();
        std::fs::write(checkouts.api.join("committed.txt"), "work\n").unwrap();
        committer
            .commit_all_logged(&checkouts.api, "work", &mut sink)
            .unwrap();
        std::fs::write(checkouts.web.join("untracked.txt"), "work\n").unwrap();
    }));

    let (_, output) = run_chat(&f, engines(&s, &f, runtime.clone()), |_| {}).await;

    let seen = runtime.seen();
    assert!(seen.api.join("committed.txt").is_file());
    assert!(seen.web.join("untracked.txt").is_file());
    assert!(line(&output, &kept(&seen.api)).contains("new commits"));
    assert!(line(&output, &kept(&seen.web)).contains("uncommitted changes"));
    assert!(git.branch_exists(&root(&f, 0), "topic"));
    assert_eq!((linked(&git, &f, 0), linked(&git, &f, 1)), (1, 1));
    assert!(!output.contains("removed the unused worktree"), "{output}");
}

#[tokio::test]
async fn a_cleanup_failure_is_reported_and_the_other_worktree_is_still_cleaned() {
    let s = crate::support::sandbox(
        "command::project::prelaunch_worktrees::a_cleanup_failure_is_reported_and_the_other_worktree_is_still_cleaned",
    );
    let f = project(&s);
    let git = GitEngine::with_env(f.env.clone());
    // A locked worktree is clean and unused, but Git refuses to remove it.
    let runtime = Arc::new(FailingRuntime::with_fault(|checkouts| {
        lock_worktree(&checkouts.web)
    }));

    let (error, output) = run_chat(&f, engines(&s, &f, runtime.clone()), |_| {}).await;

    // The launch failure stays the command's error.
    assert!(
        error.to_string().contains("injected launch failure"),
        "{error}"
    );
    let seen = runtime.seen();
    assert!(seen.web.join("package.json").is_file());
    let report = line(
        &output,
        &format!("could not clean up worktree {}", seen.web.display()),
    );
    assert!(report.contains("locked"), "{report}");
    assert!(!seen.api.exists());
    assert_eq!((linked(&git, &f, 0), linked(&git, &f, 1)), (0, 1));
}

/// What `git worktree lock` writes.
fn lock_worktree(checkout: &Path) {
    let pointer = std::fs::read_to_string(checkout.join(".git")).unwrap();
    let admin = pointer.trim().strip_prefix("gitdir: ").unwrap();
    std::fs::write(Path::new(admin).join("locked"), "in use\n").unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn a_worktree_another_launch_adopted_is_treated_as_used() {
    let s = crate::support::sandbox(
        "command::project::prelaunch_worktrees::a_worktree_another_launch_adopted_is_treated_as_used",
    );
    let f = project(&s);
    let git = GitEngine::with_env(f.env.clone());
    // While the first launch is still preparing, a second one selects the same
    // branch, picks up the primary worktree, and then fails too.
    let second = Arc::new(FailingRuntime::new());
    let second_engines = engines(&s, &f, second.clone());
    let session = f.session.clone();
    let second_output = Arc::new(Mutex::new(String::new()));
    let captured = Arc::clone(&second_output);
    let first = Arc::new(FailingRuntime::with_fault(move |_| {
        let (engines, session) = (second_engines.clone(), session.clone());
        let output = std::thread::spawn(move || {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            let bus = EventBus::new(1024);
            let mut log = bus.subscribe_log();
            let frontend = ApiDispatchFrontend::new("exec prompt", &[], bus.sender());
            runtime
                .block_on(
                    ExecPromptCommand::new(prompt_flags(topic()), engines, session)
                        .run_with_frontend(Box::new(frontend)),
                )
                .unwrap_err();
            drain(&mut log)
        })
        .join()
        .unwrap();
        *captured.lock().unwrap() = output;
    }));

    let (_, output) = run_chat(&f, engines(&s, &f, first.clone()), |_| {}).await;

    let (mine, theirs) = (first.seen(), second.seen());
    assert_eq!(mine.api, theirs.api);
    assert_ne!(mine.web, theirs.web);
    // The second launch removed only its own secondary.
    let second_output = second_output.lock().unwrap().clone();
    assert!(line(&second_output, &kept(&theirs.api)).contains("existed before this launch"));
    assert!(
        second_output.contains(&removed(&theirs.web)),
        "{second_output}"
    );
    // The creator keeps the worktree the second launch adopted.
    assert!(line(&output, &kept(&mine.api)).contains("another launch is using it"));
    assert!(mine.api.exists());
    assert!(!mine.web.exists() && !theirs.web.exists());
    assert_eq!((linked(&git, &f, 0), linked(&git, &f, 1)), (1, 0));
    // The adoption record is private data, never inside a repository.
    WorktreeAdoptions::from_env(&f.env)
        .unwrap()
        .while_locked(&mine.api, |adopted| assert!(adopted))
        .unwrap();
}

#[tokio::test]
async fn a_cancelled_launch_starts_nothing_and_leaves_no_worktrees() {
    let s = crate::support::sandbox(
        "command::project::prelaunch_worktrees::a_cancelled_launch_starts_nothing_and_leaves_no_worktrees",
    );
    let f = project(&s);
    let git = GitEngine::with_env(f.env.clone());
    let runtime = Arc::new(FailingRuntime::new());
    let cancel = tokio_util::sync::CancellationToken::new();
    cancel.cancel();

    let (error, output) = run_chat(&f, engines(&s, &f, runtime.clone()), |flags| {
        flags.cancel = cancel.clone();
    })
    .await;
    assert!(matches!(error, CommandError::Aborted), "{error:?}");
    let frontend = ApiDispatchFrontend::new("exec prompt", &[], EventBus::new(1024).sender());
    let mut flags = prompt_flags(topic());
    flags.session.cancel = cancel;
    let error = ExecPromptCommand::new(flags, engines(&s, &f, runtime.clone()), f.session.clone())
        .run_with_frontend(Box::new(frontend))
        .await
        .unwrap_err();
    assert!(matches!(error, CommandError::Aborted), "{error:?}");

    assert_eq!(runtime.builds.load(Ordering::SeqCst), 0);
    // Cancelled before preparation: no worktree is ever created.
    assert_eq!(output.matches("chat: cancelled").count(), 1, "{output}");
    assert!(!output.contains("worktree"), "{output}");
    assert_eq!((linked(&git, &f, 0), linked(&git, &f, 1)), (0, 0));
    assert!(!git.branch_exists(&root(&f, 0), "topic"));
}

#[tokio::test]
async fn a_launch_cancelled_during_image_preparation_stops_at_once_and_undoes_its_worktrees() {
    let s = crate::support::sandbox(
        "command::project::prelaunch_worktrees::a_launch_cancelled_during_image_preparation_stops_at_once_and_undoes_its_worktrees",
    );
    let f = unprepared_project(&s);
    let git = GitEngine::with_env(f.env.clone());
    let cancel = tokio_util::sync::CancellationToken::new();
    let gate = Arc::new(ImageGate::new(cancel.clone()));
    let runtime = Arc::new(FailingRuntime {
        image_gate: Some(gate.clone()),
        ..FailingRuntime::new()
    });

    let (error, output) = run_chat(&f, engines(&s, &f, runtime.clone()), |flags| {
        flags.cancel = cancel.clone();
    })
    .await;
    // Returned while image preparation is still held: the launch followed
    // its cancel, not the image lookup.
    let held = gate.release();

    assert!(held);
    assert!(matches!(error, CommandError::Aborted), "{error:?}");
    assert_eq!(error.exit_code(), 130);
    assert_eq!(runtime.builds.load(Ordering::SeqCst), 0);
    assert_eq!(output.matches("chat: cancelled").count(), 1, "{output}");
    assert!(!output.contains("Resolving agent credentials"), "{output}");
    assert!(output.contains("removed the unused worktree"), "{output}");
    assert_eq!((linked(&git, &f, 0), linked(&git, &f, 1)), (0, 0));
    assert!(!git.branch_exists(&root(&f, 0), "topic"));
}

#[tokio::test]
async fn knowable_refusals_happen_before_any_worktree_is_allocated() {
    let s = crate::support::sandbox(
        "command::project::prelaunch_worktrees::knowable_refusals_happen_before_any_worktree_is_allocated",
    );
    let f = project(&s);
    let git = GitEngine::with_env(f.env.clone());
    let runtime = Arc::new(FailingRuntime::new());

    // An agent route the project cannot deliver.
    let mut flags = chat_exec::flags();
    flags.overlay = vec![];
    flags.agent = Some("opencode".into());
    flags.launch_mode = Some(LaunchMode::Acp);
    flags.session_worktree = Some(topic());
    let frontend = ApiDispatchFrontend::new("chat", &[], EventBus::new(64).sender());
    ChatCommand::new(flags, engines(&s, &f, runtime.clone()), f.session.clone())
        .run_with_frontend(Box::new(frontend))
        .await
        .unwrap_err();

    // A malformed overlay, and an agent that does not exist.
    let mut overlay = prompt_flags(topic());
    overlay.session.overlay = vec!["not-an-overlay(".into()];
    let mut unknown = prompt_flags(topic());
    unknown.session.agent = Some("no-such-agent".into());
    for flags in [overlay, unknown] {
        let frontend = ApiDispatchFrontend::new("exec prompt", &[], EventBus::new(64).sender());
        ExecPromptCommand::new(flags, engines(&s, &f, runtime.clone()), f.session.clone())
            .run_with_frontend(Box::new(frontend))
            .await
            .unwrap_err();
    }

    // No workflow allocates one for a malformed command overlay either.
    let workflow = write_workflow(&s);
    let mut flags = workflow_flags(&workflow);
    flags.overlay = vec!["not-an-overlay(".into()];
    let (result, output) = run_workflow(&f, engines(&s, &f, runtime.clone()), flags).await;
    assert!(result.is_err(), "{output}");

    assert_eq!(runtime.builds.load(Ordering::SeqCst), 0);
    for binding in [0, 1] {
        assert_eq!(linked(&git, &f, binding), 0);
        assert_eq!(branches(&git, &f, binding).len(), 1);
    }
}

#[tokio::test]
async fn a_started_container_owns_the_checkouts_and_nothing_is_removed() {
    let mut s = crate::support::sandbox(
        "command::project::prelaunch_worktrees::a_started_container_owns_the_checkouts_and_nothing_is_removed",
    );
    s.env_mut().set("AWMAN_TEST_DOCKER", "1");
    let mut f = project(&s);
    f.session
        .add_overrides(ConfigOverrides::new(vec![(
            "runtime.kind".into(),
            serde_json::json!("docker"),
        )]))
        .unwrap();
    let docker = s.install_fake(crate::support::fake_cli_exe(), "docker");
    awman_test_support::fakes::docker_cli_baseline(&docker);
    docker
        .on(&["image", "inspect"])
        .stdout("HOME=/home/awman\n");
    docker.on(&["run"]).stderr("agent failed\n").exit(42);
    docker.on(&["stop"]);
    docker.on(&["rm"]);
    let git = GitEngine::with_env(f.env.clone());
    let engines = Engines::build(&f.session).unwrap();
    let mut flags = chat_exec::flags();
    flags.overlay = vec![];
    flags.session_worktree = Some(topic());
    let bus = EventBus::new(1024);
    let mut log = bus.subscribe_log();
    let frontend = ApiDispatchFrontend::new("chat", &[], bus.sender());

    let outcome = ChatCommand::new(flags, engines, f.session.clone())
        .run_with_frontend(Box::new(frontend))
        .await;
    let output = drain(&mut log);

    assert!(
        docker
            .calls()
            .iter()
            .any(|c| c.argv.first().is_some_and(|a| a == "run")),
        "{outcome:?}\n{output}"
    );
    assert_eq!(
        (linked(&git, &f, 0), linked(&git, &f, 1)),
        (1, 1),
        "{outcome:?}\n{output}"
    );
    assert!(!output.contains("removed the unused worktree"), "{output}");
}

// ─── exec workflow ───────────────────────────────────────────────────────────

/// Outside every repository, so no worktree preparation sees a dirty checkout.
fn write_workflow(s: &TestSandbox) -> PathBuf {
    let path = s.work().join("two-repos.toml");
    std::fs::write(&path, "[[step]]\nname = \"api\"\nprompt = \"change\"\n").unwrap();
    path
}

fn workflow_flags(workflow: &Path) -> ExecWorkflowCommandFlags {
    ExecWorkflowCommandFlags {
        workflow: Some(workflow.to_path_buf()),
        work_item: None,
        non_interactive: true,
        plan: false,
        allow_docker: false,
        worktree: true,
        yolo: false,
        yolo_authorized: false,
        auto: false,
        auto_explicit: false,
        agent: Some("codex".into()),
        model: None,
        launch_mode: None,
        overlay: vec![],
        agent_flags: None,
        max_concurrent: None,
        dynamic: false,
        leader: None,
        on_dirty_merge_target: None,
        on_merge_failure: None,
        on_existing_worktree: None,
        prerequisites: Box::new(PrerequisiteFlags::default()),
        stored_prerequisite_policy: None,
        overlay_source: awman::data::config::overlays::OverlaySource::Cli,
    }
}

async fn run_workflow(
    f: &Fixture,
    engines: Engines,
    flags: ExecWorkflowCommandFlags,
) -> (Result<Option<i32>, CommandError>, String) {
    let bus = EventBus::new(4096);
    let mut log = bus.subscribe_log();
    let frontend = ApiDispatchFrontend::new("exec workflow", &[], bus.sender());
    let result = ExecWorkflowCommand::new(flags, engines, f.session.clone())
        .run_with_frontend(Box::new(frontend))
        .await
        .map(|outcome| outcome.exit_code);
    (result, drain(&mut log))
}

#[tokio::test(flavor = "multi_thread")]
async fn workflow_first_launch_failure_removes_the_worktrees_it_created() {
    let s = crate::support::sandbox(
        "command::project::prelaunch_worktrees::workflow_first_launch_failure_removes_the_worktrees_it_created",
    );
    let f = project(&s);
    let git = GitEngine::with_env(f.env.clone());
    let runtime = Arc::new(FailingRuntime::new());
    let workflow = write_workflow(&s);

    let (result, output) = run_workflow(
        &f,
        engines(&s, &f, runtime.clone()),
        workflow_flags(&workflow),
    )
    .await;

    assert_ne!(result.as_ref().ok(), Some(&Some(0)), "{output}");
    assert!(runtime.builds.load(Ordering::SeqCst) > 0, "{output}");
    let seen = runtime.seen();
    for path in [&seen.api, &seen.web] {
        assert!(!path.exists(), "{}\n{output}", path.display());
        assert!(output.contains(&removed(path)), "{output}");
    }
    for binding in [0, 1] {
        assert_eq!(linked(&git, &f, binding), 0);
        assert_eq!(branches(&git, &f, binding).len(), 1);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn workflow_failure_keeps_resumed_and_dirty_worktrees_and_reports_cleanup_failures() {
    let s = crate::support::sandbox(
        "command::project::prelaunch_worktrees::workflow_failure_keeps_resumed_and_dirty_worktrees_and_reports_cleanup_failures",
    );
    let f = project(&s);
    let git = GitEngine::with_env(f.env.clone());
    let workflow = write_workflow(&s);

    // A locked secondary cannot be removed; a dirty primary is not.
    let runtime = Arc::new(FailingRuntime::with_fault(|checkouts| {
        std::fs::write(checkouts.api.join("untracked.txt"), "work\n").unwrap();
        lock_worktree(&checkouts.web);
    }));
    let (_, output) = run_workflow(
        &f,
        engines(&s, &f, runtime.clone()),
        workflow_flags(&workflow),
    )
    .await;
    let first = runtime.seen();
    assert!(first.api.join("untracked.txt").is_file(), "{output}");
    assert!(line(&output, &kept(&first.api)).contains("uncommitted changes"));
    assert!(line(
        &output,
        &format!("could not clean up worktree {}", first.web.display())
    )
    .contains("locked"));

    // The next attempt adopts both: they pre-exist, so both stay and are named.
    let runtime = Arc::new(FailingRuntime::new());
    let mut flags = workflow_flags(&workflow);
    flags.on_existing_worktree = Some(ExistingWorktreeDecision::Resume);
    let (_, output) = run_workflow(&f, engines(&s, &f, runtime.clone()), flags).await;
    assert!(runtime.builds.load(Ordering::SeqCst) > 0, "{output}");
    assert!(first.api.join("untracked.txt").is_file());
    assert!(first.web.join("package.json").is_file());
    assert!(!output.contains("removed the unused worktree"), "{output}");
    assert_eq!((linked(&git, &f, 0), linked(&git, &f, 1)), (1, 1));
}

#[tokio::test(flavor = "multi_thread")]
async fn workflow_removes_a_new_secondary_but_keeps_the_preexisting_primary() {
    let s = crate::support::sandbox(
        "command::project::prelaunch_worktrees::workflow_removes_a_new_secondary_but_keeps_the_preexisting_primary",
    );
    let f = project(&s);
    let git = GitEngine::with_env(f.env.clone());
    let workflow = write_workflow(&s);
    let mut flags = workflow_flags(&workflow);
    flags.on_existing_worktree = Some(ExistingWorktreeDecision::Resume);

    // Leave only the primary behind: first a failed run keeps it (dirty), and
    // its secondary is removed.
    let dirty = Arc::new(FailingRuntime::with_fault(|checkouts| {
        std::fs::write(checkouts.api.join("untracked.txt"), "work\n").unwrap();
    }));
    let _ = run_workflow(&f, engines(&s, &f, dirty.clone()), flags.clone()).await;
    let first = dirty.seen();
    assert!(first.api.exists() && !first.web.exists());

    let runtime = Arc::new(FailingRuntime::new());
    let (result, output) = run_workflow(&f, engines(&s, &f, runtime.clone()), flags).await;

    // The previous secondary was removed. A newly allocated checkout cannot
    // replace the saved resume map, even if the filesystem reuses its inode.
    assert!(
        result.unwrap_err().to_string().contains("checkout map"),
        "{output}"
    );
    assert_eq!(runtime.builds.load(Ordering::SeqCst), 0);
    assert!(runtime.seen.lock().unwrap().is_none());
    assert!(first.api.join("untracked.txt").is_file(), "{output}");
    assert!(!first.web.exists(), "{output}");
    assert!(output.contains(&removed(&first.web)), "{output}");
    let report = line(&output, &kept(&first.api));
    assert!(
        report.contains("existed before this launch") || report.contains("resumed run"),
        "{report}"
    );
    assert_eq!((linked(&git, &f, 0), linked(&git, &f, 1)), (1, 0));
}

/// A cancelled run stops at its image preparation (which takes the run's
/// token), before any worktree is made: nothing is built or left behind.
#[tokio::test(flavor = "multi_thread")]
async fn a_cancelled_workflow_leaves_no_worktrees() {
    let s = crate::support::sandbox(
        "command::project::prelaunch_worktrees::a_cancelled_workflow_leaves_no_worktrees",
    );
    let f = project(&s);
    let git = GitEngine::with_env(f.env.clone());
    let runtime = Arc::new(FailingRuntime::new());
    let workflow = write_workflow(&s);
    let cancel = tokio_util::sync::CancellationToken::new();
    cancel.cancel();
    let bus = EventBus::new(4096);
    let mut log = bus.subscribe_log();
    let frontend = ApiDispatchFrontend::new("exec workflow", &[], bus.sender());

    let outcome = ExecWorkflowCommand::new(
        workflow_flags(&workflow),
        engines(&s, &f, runtime.clone()),
        f.session.clone(),
    )
    .with_cancellation(cancel)
    .run_with_frontend(Box::new(frontend))
    .await;
    let output = drain(&mut log);

    assert!(
        matches!(outcome, Err(CommandError::Aborted)),
        "{outcome:?}\n{output}"
    );
    assert_eq!(runtime.builds.load(Ordering::SeqCst), 0);
    for binding in [0, 1] {
        assert_eq!(linked(&git, &f, binding), 0);
        assert_eq!(branches(&git, &f, binding).len(), 1);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_dynamic_leader_that_never_starts_leaves_no_worktrees() {
    let s = crate::support::sandbox(
        "command::project::prelaunch_worktrees::a_dynamic_leader_that_never_starts_leaves_no_worktrees",
    );
    let f = project(&s);
    let git = GitEngine::with_env(f.env.clone());
    // A work item in the project's setup root and in the primary repository,
    // committed so no worktree preparation sees a dirty checkout.
    for base in [f.pin.setup_root.path().to_path_buf(), root(&f, 0)] {
        let items = base.join("aspec/work-items");
        std::fs::create_dir_all(&items).unwrap();
        std::fs::write(items.join("0001-change.md"), "# Change\n\nBoth.\n").unwrap();
    }
    git.commit_all_logged(
        &root(&f, 0),
        "work item",
        &mut RecordingMessageSink::default(),
    )
    .unwrap();
    let runtime = Arc::new(FailingRuntime::new());
    let mut flags = workflow_flags(Path::new("unused"));
    flags.workflow = None;
    // Both sources deliberately contain the item; select the project source
    // explicitly so this test reaches the leader's prelaunch cleanup path.
    flags.work_item = Some("project:local:1".into());
    flags.worktree = false;
    flags.dynamic = true;
    flags.leader = Some("codex::gpt-5".into());

    let (result, output) = run_workflow(&f, engines(&s, &f, runtime.clone()), flags).await;

    assert!(result.is_err(), "{result:?}\n{output}");
    assert!(
        runtime.builds.load(Ordering::SeqCst) > 0,
        "{result:?}\n{output}"
    );
    let seen = runtime.seen();
    for path in [&seen.api, &seen.web] {
        assert!(!path.exists(), "{}\n{output}", path.display());
        assert!(output.contains(&removed(path)), "{output}");
    }
    for binding in [0, 1] {
        assert_eq!(linked(&git, &f, binding), 0);
        assert_eq!(branches(&git, &f, binding).len(), 1);
    }
}

/// A launch that loses the creation race (the path already exists) must never
/// erase a third launch's adoption, so the creator's cleanup still keeps the
/// checkout that launch uses (review finding: delayed forget).
#[test]
fn a_launch_that_lost_creation_never_erases_another_launchs_adoption() {
    use awman::command::project::worktree_guard::PrelaunchWorktreeGuard;
    use awman::data::project::worktree_guard::{PrelaunchWorktree, WorktreeOrigin};
    let s = crate::support::sandbox(
        "command::project::prelaunch_worktrees::a_launch_that_lost_creation_never_erases_another_launchs_adoption",
    );
    let repo = awman_test_support::fixtures::RepoBuilder::new(&s, "api")
        .file("README.md", "test\n")
        .init();
    let env = crate::support::env_snapshot(&s);
    let git = GitEngine::with_env(env.clone());
    let adoptions = WorktreeAdoptions::from_env(&env).unwrap();
    let path = s.work().join("shared-tree");
    let head = git.head_sha(repo.path()).unwrap();
    let mut sink = RecordingMessageSink::default();
    // A wins creation.
    adoptions
        .create_at(&path, || {
            git.create_worktree_logged(repo.path(), &path, "attempt-owned", &mut sink)
        })
        .unwrap();
    // C adopts the checkout and starts using it.
    adoptions.adopt(&path).unwrap();
    // B observed absence earlier and now tries to create the same path.
    let lost = adoptions.create_at(&path, || {
        git.create_worktree_logged(repo.path(), &path, "late-attempt", &mut sink)
    });
    assert!(lost.is_err());
    assert!(adoptions.while_locked(&path, |adopted| adopted).unwrap());
    // A then fails prelaunch: its cleanup must keep C's checkout.
    let mut guard = PrelaunchWorktreeGuard::new(Arc::new(git.clone()), uuid::Uuid::nil());
    guard.track(PrelaunchWorktree {
        binding: None,
        repo_root: repo.path().into(),
        path: path.clone(),
        branch: "attempt-owned".into(),
        origin: WorktreeOrigin::CreatedByAttempt,
        created_at_commit: Some(head),
        branch_created: true,
    });
    drop(guard);
    assert!(path.exists());
    assert!(git
        .local_branch_exists(repo.path(), "attempt-owned")
        .unwrap());
    s.finish();
}

/// Cleanup's branch deletion is a compare-and-swap: a commit landing after
/// the comparison keeps the branch (review finding: non-atomic delete).
#[cfg(unix)]
#[test]
fn a_branch_that_moves_just_before_deletion_is_kept() {
    use std::os::unix::fs::PermissionsExt;
    let s = crate::support::sandbox(
        "command::project::prelaunch_worktrees::a_branch_that_moves_just_before_deletion_is_kept",
    );
    let repo = awman_test_support::fixtures::RepoBuilder::new(&s, "api")
        .file("README.md", "test\n")
        .init();
    let old = repo.git(&["rev-parse", "HEAD"]).trim().to_string();
    repo.write("README.md", "concurrent commit\n");
    let new = repo.commit("work that must remain reachable");
    repo.git(&["branch", "cleanup-race", &old]);
    let real = s
        .command("sh")
        .args(["-c", "command -v git"])
        .run()
        .stdout_text();
    let bin = s.work().join("race-bin");
    std::fs::create_dir_all(&bin).unwrap();
    let wrapper = bin.join("git");
    // Advance the branch immediately before any ref deletion runs.
    std::fs::write(
        &wrapper,
        format!(
            "#!/bin/sh\ncase \" $* \" in\n *\" update-ref -d \"*|*\" branch -D \"*) '{real}' -C '{repo}' update-ref refs/heads/cleanup-race {new};;\nesac\nexec '{real}' \"$@\"\n",
            real = real.trim(),
            repo = repo.path().display(),
        ),
    )
    .unwrap();
    std::fs::set_permissions(&wrapper, std::fs::Permissions::from_mode(0o700)).unwrap();
    let mut vars: std::collections::BTreeMap<String, String> = s
        .env()
        .iter()
        .map(|(k, v)| {
            (
                k.to_string_lossy().into_owned(),
                v.to_string_lossy().into_owned(),
            )
        })
        .collect();
    let path = format!("{}:{}", bin.display(), vars.get("PATH").unwrap());
    vars.insert("PATH".into(), path);
    let git = GitEngine::with_env(
        awman::data::config::env::EnvSnapshot::from_full_env(vars)
            .with_invocation(s.work(), vec!["awman".into()]),
    );
    let deleted = git
        .delete_branch_at(repo.path(), "cleanup-race", &old)
        .unwrap();
    assert!(!deleted);
    assert_eq!(
        repo.git(&["rev-parse", "refs/heads/cleanup-race"]).trim(),
        new.trim()
    );
    s.finish();
}

/// A launch that cannot durably record its use of an existing worktree is
/// refused before anything starts (review finding: adoption failure was only
/// a warning).
#[tokio::test]
async fn a_launch_that_cannot_record_its_adoption_is_refused() {
    let s = crate::support::sandbox(
        "command::project::prelaunch_worktrees::a_launch_that_cannot_record_its_adoption_is_refused",
    );
    let f = project(&s);
    let git = GitEngine::with_env(f.env.clone());
    let mut sink = RecordingMessageSink::default();
    let mine = s.work().join("mine");
    git.create_worktree_logged(&root(&f, 0), &mine, "topic", &mut sink)
        .unwrap();
    // The private adoption directory cannot be created.
    let adoptions = awman::data::fs::data_paths::data_home(&f.env)
        .unwrap()
        .join("worktree-adoptions");
    std::fs::create_dir_all(adoptions.parent().unwrap()).unwrap();
    std::fs::write(&adoptions, "not a directory").unwrap();
    let runtime = Arc::new(FailingRuntime::new());
    let bus = EventBus::new(1024);
    let frontend = ApiDispatchFrontend::new("exec prompt", &[], bus.sender());

    let error = ExecPromptCommand::new(
        prompt_flags(topic()),
        engines(&s, &f, runtime.clone()),
        f.session.clone(),
    )
    .run_with_frontend(Box::new(frontend))
    .await
    .unwrap_err();

    assert!(error.to_string().contains("refusing to launch"), "{error}");
    assert_eq!(runtime.builds.load(Ordering::SeqCst), 0);
    assert!(mine.exists());
}

// ─── WI 0142 §2: admission refusals and cancellation after the build ─────────

/// A Default session at the primary repository (no project, no worktree),
/// launching the lease-provisioned images: no image is built.
fn default_session(f: &Fixture, agents: &[&str]) -> Session {
    let mut session = Session::open_at_git_root(
        root(f, 0),
        root(f, 0),
        awman::data::session::SessionOpenOptions {
            env: Some(f.env.clone()),
            ..Default::default()
        },
    )
    .unwrap();
    session
        .add_overrides(ConfigOverrides::new(vec![(
            "agents.auth.refresh.enabled".into(),
            serde_json::json!(false),
        )]))
        .unwrap();
    session.set_lease_images(LeaseImageBinding {
        project: format!("sha256:{}", "b".repeat(64)),
        agents: agents
            .iter()
            .map(|agent| (agent.to_string(), format!("sha256:{}", "a".repeat(64))))
            .collect(),
    });
    session
}

fn engines_for(s: &TestSandbox, session: &Session, runtime: Arc<FailingRuntime>) -> Engines {
    let mut engines = chat_exec::engines(s, session, Arc::new(chat_exec::Runtime::new()));
    engines.agent_engine = Arc::new(AgentEngine::new(
        Arc::clone(&engines.overlay_engine) as Arc<OverlayEngine>,
        runtime.clone(),
    ));
    engines.runtime = runtime;
    engines
}

/// Run `launch` while its build is held: once the build is held, cancel the
/// invocation, then release the build. Deterministic: the barrier, not a
/// timer, orders the cancel inside the build.
async fn cancel_during_held_build<T: Send + 'static>(
    hold: &Arc<BuildHold>,
    cancel: &tokio_util::sync::CancellationToken,
    launch: impl std::future::Future<Output = T> + Send + 'static,
) -> T {
    let task = tokio::spawn(launch);
    let held = hold.clone();
    let was_held = tokio::task::spawn_blocking(move || held.wait_held())
        .await
        .unwrap();
    cancel.cancel();
    hold.release();
    assert!(was_held, "the launch never reached its build");
    task.await.unwrap()
}

/// Review L2: cancelling a workflow build must not start even its first step.
#[tokio::test(flavor = "multi_thread")]
async fn a_cancelled_workflow_build_never_starts_or_adopts_its_worktrees() {
    let s = crate::support::sandbox(
        "command::project::prelaunch_worktrees::a_cancelled_workflow_build_never_starts_or_adopts_its_worktrees",
    );
    let f = project(&s);
    let git = GitEngine::with_env(f.env.clone());
    let hold = Arc::new(BuildHold::default());
    let runtime = Arc::new(FailingRuntime {
        build_hold: Some(hold.clone()),
        ..FailingRuntime::new()
    });
    let workflow = write_workflow(&s);
    let cancel = tokio_util::sync::CancellationToken::new();
    let bus = EventBus::new(4096);
    let mut log = bus.subscribe_log();
    let frontend = ApiDispatchFrontend::new("exec workflow", &[], bus.sender());
    let command = ExecWorkflowCommand::new(
        workflow_flags(&workflow),
        engines(&s, &f, runtime.clone()),
        f.session.clone(),
    )
    .with_cancellation(cancel.clone());
    let result = cancel_during_held_build(&hold, &cancel, async move {
        command.run_with_frontend(Box::new(frontend)).await
    })
    .await;
    let output = drain(&mut log);
    assert_eq!(hold.counts(), (0, 1), "{output}");
    assert_eq!(result.unwrap().exit_code, Some(130), "{output}");
    assert_eq!(
        output.matches("removed the unused worktree").count(),
        2,
        "{output}"
    );
    for binding in [0, 1] {
        assert_eq!(linked(&git, &f, binding), 0);
    }
}

/// Review L1: image readiness and post-worktree preflight use the admitted
/// custom definition even if its file disappears during preparation.
#[tokio::test(flavor = "multi_thread")]
async fn workflow_preparation_keeps_the_admitted_definition_after_a_source_change() {
    use awman::data::session::AgentName;
    use awman::engine::agent::AgentRegistry;
    let s = crate::support::sandbox(
        "command::project::prelaunch_worktrees::workflow_preparation_keeps_the_admitted_definition_after_a_source_change",
    );
    let mut f = project(&s);
    let agent = AgentName::new("reviewer").unwrap();
    let path = f.pin.setup_root.path().join(".awman/agents/reviewer.toml");
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(&path, "schema = 1\ndisplay_name = \"Reviewer\"\n[run]\ncommand = [\"reviewer\"]\nnon_interactive = \"--print\"\n[image]\ninstall = [\"true\"]\n").unwrap();
    let untrusted =
        AgentRegistry::load_untrusted(&f.env, &agent, Some(f.pin.setup_root.path())).unwrap();
    AgentRegistry::record_approval(
        &f.env,
        untrusted.definition(),
        Some(f.pin.setup_root.path()),
    )
    .unwrap();
    f.session.set_lease_images(LeaseImageBinding {
        project: format!("sha256:{}", "b".repeat(64)),
        agents: [("reviewer".into(), format!("sha256:{}", "a".repeat(64)))].into(),
    });
    let runtime = Arc::new(FailingRuntime {
        image_fault: Mutex::new(Some(Box::new(move || std::fs::remove_file(path).unwrap()))),
        ..FailingRuntime::new()
    });
    let workflow = write_workflow(&s);
    let mut flags = workflow_flags(&workflow);
    flags.agent = Some("reviewer".into());
    let (result, output) = run_workflow(&f, engines(&s, &f, runtime.clone()), flags).await;
    assert!(
        runtime.image_fault.lock().unwrap().is_none(),
        "fault was not reached"
    );
    assert_eq!(
        runtime.builds.load(Ordering::SeqCst),
        1,
        "{result:?}\n{output}"
    );
    assert!(
        result
            .unwrap_err()
            .to_string()
            .contains("injected launch failure"),
        "{output}"
    );
    let seen = runtime.seen();
    assert!(!seen.api.exists() && !seen.web.exists(), "{output}");
}

/// Every chat and `exec prompt` route through the production command: a
/// cancel that arrives while the (noncancellable) build runs keeps the build
/// result until it settles, disposes the instance, starts no transport, ends
/// 130 and removes the unused worktrees this attempt created.
#[tokio::test(flavor = "multi_thread")]
async fn a_cancel_during_a_held_build_starts_nothing_and_settles_every_resource() {
    let s = crate::support::sandbox(
        "command::project::prelaunch_worktrees::a_cancel_during_a_held_build_starts_nothing_and_settles_every_resource",
    );
    let f = project(&s);
    let git = GitEngine::with_env(f.env.clone());
    for command in ["chat", "exec prompt"] {
        let hold = Arc::new(BuildHold::default());
        let runtime = Arc::new(FailingRuntime {
            build_hold: Some(hold.clone()),
            ..FailingRuntime::new()
        });
        let cancel = tokio_util::sync::CancellationToken::new();
        let bus = EventBus::new(1024);
        let mut log = bus.subscribe_log();
        let engines = engines(&s, &f, runtime.clone());
        let session = f.session.clone();
        let launch: std::pin::Pin<
            Box<dyn std::future::Future<Output = Result<(), CommandError>> + Send>,
        > = if command == "chat" {
            let mut flags = chat_exec::flags();
            flags.overlay = vec![];
            flags.non_interactive = false;
            flags.session_worktree = Some(topic());
            flags.cancel = cancel.clone();
            let frontend = ApiDispatchFrontend::new("chat", &[], bus.sender());
            Box::pin(async move {
                ChatCommand::new(flags, engines, session)
                    .run_with_frontend(Box::new(frontend))
                    .await
                    .map(|_| ())
            })
        } else {
            let mut flags = prompt_flags(topic());
            flags.session.cancel = cancel.clone();
            let frontend = ApiDispatchFrontend::new("exec prompt", &[], bus.sender());
            Box::pin(async move {
                ExecPromptCommand::new(flags, engines, session)
                    .run_with_frontend(Box::new(frontend))
                    .await
                    .map(|_| ())
            })
        };

        let error = cancel_during_held_build(&hold, &cancel, launch)
            .await
            .unwrap_err();
        let output = drain(&mut log);

        assert!(
            matches!(error, CommandError::Aborted),
            "{command}: {error:?}"
        );
        assert_eq!(error.exit_code(), 130);
        assert_eq!(runtime.builds.load(Ordering::SeqCst), 1, "{command}");
        // The build's result was kept and disposed; no transport started it.
        assert_eq!(hold.counts(), (0, 1), "{command}");
        assert_eq!(
            output.matches(&format!("{command}: cancelled")).count(),
            1,
            "{command}: {output}"
        );
        assert!(!output.contains("Launching agent"), "{command}: {output}");
        assert!(
            output.contains("removed the unused worktree"),
            "{command}: {output}"
        );
        assert_eq!(
            (linked(&git, &f, 0), linked(&git, &f, 1)),
            (0, 0),
            "{command}"
        );
        assert!(!git.branch_exists(&root(&f, 0), "topic"), "{command}");
    }
}

/// The ACP transport shares the same start boundary: a cancel during the
/// build starts no ACP session.
#[tokio::test(flavor = "multi_thread")]
async fn a_cancel_during_a_held_build_starts_no_acp_session() {
    let s = crate::support::sandbox(
        "command::project::prelaunch_worktrees::a_cancel_during_a_held_build_starts_no_acp_session",
    );
    let f = project(&s);
    let session = default_session(&f, &["opencode"]);
    let hold = Arc::new(BuildHold::default());
    let runtime = Arc::new(FailingRuntime {
        build_hold: Some(hold.clone()),
        ..FailingRuntime::new()
    });
    let cancel = tokio_util::sync::CancellationToken::new();
    let bus = EventBus::new(1024);
    let mut log = bus.subscribe_log();
    let mut flags = chat_exec::flags();
    flags.overlay = vec![];
    flags.agent = Some("opencode".into());
    flags.launch_mode = Some(LaunchMode::Acp);
    flags.cancel = cancel.clone();
    let frontend = ApiDispatchFrontend::new("chat", &[], bus.sender());
    let engines = engines_for(&s, &session, runtime.clone());
    let launch = async move {
        ChatCommand::new(flags, engines, session)
            .run_with_frontend(Box::new(frontend))
            .await
            .map(|_| ())
    };

    let error = cancel_during_held_build(&hold, &cancel, launch)
        .await
        .unwrap_err();
    let output = drain(&mut log);

    assert!(
        matches!(error, CommandError::Aborted),
        "{error:?}\n{output}"
    );
    assert_eq!(error.exit_code(), 130);
    assert_eq!(hold.counts(), (0, 1), "{output}");
    assert_eq!(output.matches("chat: cancelled").count(), 1, "{output}");
    assert!(!output.contains("Launching agent"), "{output}");
}

/// Predictable capability refusals happen at admission, with the existing
/// typed capability errors: no worktree, image lookup, credential, profile or
/// build. Interactive OpenCode v2 with `--model` takes its model-fallback
/// interface, which has no yolo option.
#[tokio::test(flavor = "multi_thread")]
async fn interactive_opencode_v2_with_model_and_explicit_yolo_refuses_at_admission() {
    let s = crate::support::sandbox(
        "command::project::prelaunch_worktrees::interactive_opencode_v2_with_model_and_explicit_yolo_refuses_at_admission",
    );
    let f = project(&s);
    let git = GitEngine::with_env(f.env.clone());
    let runtime = Arc::new(FailingRuntime::new());

    let (error, output) = run_chat(&f, engines(&s, &f, runtime.clone()), |flags| {
        flags.agent = Some("opencode-v2".into());
        flags.model = Some("provider/model".into());
        flags.non_interactive = false;
        flags.yolo = awman::command::commands::launch_policy::ModeRequest {
            value: true,
            explicit: true,
        };
    })
    .await;

    assert!(
        matches!(
            error,
            CommandError::Engine(EngineError::AgentModeUnsupported { mode: "yolo", .. })
        ),
        "{error:?}\n{output}"
    );
    assert!(error.to_string().contains("--model with --yolo"), "{error}");
    assert_eq!(runtime.builds.load(Ordering::SeqCst), 0);
    assert_eq!(runtime.image_lookups.load(Ordering::SeqCst), 0, "{output}");
    assert!(!output.contains("Resolving agent credentials"), "{output}");
    assert!(!output.contains("worktree"), "{output}");
    assert_eq!((linked(&git, &f, 0), linked(&git, &f, 1)), (0, 0));
    assert!(!git.branch_exists(&root(&f, 0), "topic"));

    // The same agent in a workflow is refused by workflow admission, before
    // its setup command, worktrees or images.
    let workflow = s.work().join("fallback-yolo.toml");
    let marker = s.work().join("setup-ran");
    std::fs::write(
        &workflow,
        format!(
            "[[setup]]\ntype = \"run_shell\"\ncommand = \"touch {}\"\n\n[[step]]\nname = \"api\"\nagent = \"opencode-v2\"\nmodel = \"provider/model\"\nprompt = \"change\"\n",
            marker.display()
        ),
    )
    .unwrap();
    let mut flags = workflow_flags(&workflow);
    flags.non_interactive = false;
    flags.yolo = true;
    flags.yolo_authorized = true;
    let (result, output) = run_workflow(&f, engines(&s, &f, runtime.clone()), flags).await;
    let error = result.unwrap_err();
    assert!(
        matches!(
            error,
            CommandError::Engine(EngineError::AgentModeUnsupported { mode: "yolo", .. })
        ),
        "{error:?}\n{output}"
    );
    assert!(!marker.exists());
    assert_eq!(runtime.builds.load(Ordering::SeqCst), 0);
    assert_eq!(runtime.image_lookups.load(Ordering::SeqCst), 0, "{output}");
    assert_eq!((linked(&git, &f, 0), linked(&git, &f, 1)), (0, 0));
}

#[tokio::test(flavor = "multi_thread")]
async fn cancellation_during_build_starts_neither_interactive_nor_headless_automation() {
    use awman::command::commands::launch_policy::settings_profile::ProfileRequest;
    use awman::data::automation::AutomationMode;
    for headless in [false, true] {
        let s = crate::support::sandbox("command::project::prelaunch_worktrees::cancellation_during_build_starts_neither_interactive_nor_headless_automation");
        let f = project(&s);
        let session = default_session(&f, &["codex"]);
        let hold = Arc::new(BuildHold::default());
        let runtime = Arc::new(FailingRuntime {
            build_hold: Some(hold.clone()),
            ..FailingRuntime::new()
        });
        let cancel = tokio_util::sync::CancellationToken::new();
        let mut flags = prompt_flags(topic());
        flags.session.session_worktree = None;
        flags.session.overlay.clear();
        flags.session.agent = Some("codex".into());
        flags.session.non_interactive = headless;
        flags.session.automation = Some(AutomationMode::Auto);
        flags.session.profile = ProfileRequest::parse(Some("cancelled"), None).unwrap();
        flags.session.cancel = cancel.clone();
        let e = engines_for(&s, &session, runtime.clone());
        let error = cancel_during_held_build(&hold, &cancel, async move {
            ExecPromptCommand::new(flags, e, session)
                .run_with_frontend(Box::new(chat_exec::frontend("exec prompt")))
                .await
        })
        .await
        .unwrap_err();
        assert!(
            matches!(error, CommandError::Aborted),
            "headless={headless}: {error}"
        );
        assert_eq!(error.exit_code(), 130);
        assert_eq!(runtime.builds.load(Ordering::SeqCst), 1);
        assert_eq!(
            hold.counts(),
            (0, 1),
            "headless={headless}: no transport started; prepared instance disposed"
        );
    }
}
mod naming_review;

#[tokio::test]
async fn a_fast_forwarded_worktree_names_the_submodule_that_was_not_checked() {
    use awman_test_support::fixtures::RepoBuilder;
    let s = crate::support::sandbox(
        "command::project::prelaunch_worktrees::a_fast_forwarded_worktree_names_the_submodule_that_was_not_checked",
    );
    let f = project(&s);
    let git = GitEngine::with_env(f.env.clone());
    let mut sink = RecordingMessageSink::default();
    let run = |dir: &Path, args: &[&str]| {
        s.command("git")
            .args(args)
            .current_dir(dir)
            .run()
            .assert_success();
    };
    let api = root(&f, 0);
    RepoBuilder::at(&s, api.join("sub")).file("f", "f").init();
    // awman's own commit leaves a nested repository out, so Git records it.
    run(&api, &["add", "sub"]);
    run(
        &api,
        &[
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@awman.invalid",
            "commit",
            "-q",
            "-m",
            "record sub",
        ],
    );
    let mine = s.work().join("mine");
    git.create_worktree_logged(&api, &mine, "topic", &mut sink)
        .unwrap();
    // The same content, date and author give the recorded commit.
    RepoBuilder::at(&s, mine.join("sub")).file("f", "f").init();
    // The remote's branch is one commit ahead.
    let bare = s.work().join("origin.git");
    let bare = bare.to_str().unwrap();
    run(&api, &["init", "-q", "--bare", bare]);
    run(&api, &["remote", "add", "origin", bare]);
    std::fs::write(api.join("newer"), "newer").unwrap();
    git.commit_all_logged(&api, "newer", &mut sink).unwrap();
    run(&api, &["push", "-q", "origin", "HEAD:refs/heads/topic"]);

    let (_, output) = run_chat(&f, engines(&s, &f, Arc::new(FailingRuntime::new())), |_| {}).await;

    assert!(output.contains("Fast-forwarded 'topic'"), "{output}");
    assert!(mine.join("newer").exists());
    line(&output, "sub: awman did not check inside");
}
