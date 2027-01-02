//! Lifecycle policy with a controlled runtime; no host provider or daemon.
use awman::{
    command::{commands::launch_policy::settings_profile::*, error::CommandError},
    data::{
        fs::{agent_profiles::*, private_files::create_private_dir, DataPaths},
        session::{AgentHandle, AgentName, Session, SessionOpenOptions},
        settings_profile::{NativeSessionId, ProfileState, SettingsProfileName},
    },
    engine::{
        agent::{first_party::first_party, AgentRunOptions},
        agent_runtime::{AgentInstance, AgentRuntimeEngine, AgentStats, Capabilities},
        error::EngineError,
    },
};
use awman_test_support::TestSandbox;
use std::{
    sync::{Arc, Mutex},
    time::Duration,
};
mod recovery;

#[derive(Default)]
struct Resources {
    handle: Option<AgentHandle>,
    label: Option<String>,
    running: bool,
    unavailable: bool,
    /// Created and not started: only the listings of every state have it.
    unlisted: bool,
    /// Still listed, but gone by the time it is inspected.
    vanished: bool,
    stops: usize,
    removes: usize,
    stop_uncertain: bool,
    disappear_on_stop: bool,
    replace_on_stop: bool,
}
pub(super) struct Runtime {
    name: &'static str,
    caps: Capabilities,
    resources: Mutex<Resources>,
    /// The guest HOME the image reports.
    pub(super) home: Mutex<String>,
    /// `None`: a runtime without an endpoint identity.
    endpoint: Mutex<Option<&'static str>>,
}
impl Runtime {
    pub(super) fn new() -> Arc<Self> {
        Self::named("profile-test")
    }
    fn named(name: &'static str) -> Arc<Self> {
        Arc::new(Self {
            name,
            caps: Capabilities {
                image_acquisition: awman::engine::agent_runtime::ImageAcquisition::Build,
                per_launch_vm_settings: false,
            },
            resources: Default::default(),
            home: Mutex::new("/root".into()),
            endpoint: Default::default(),
        })
    }
}
impl AgentRuntimeEngine for Runtime {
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
        self.name
    }
    fn project_runtime_endpoint(&self) -> Result<String, EngineError> {
        let endpoint = *self.endpoint.lock().unwrap();
        endpoint
            .map(str::to_owned)
            .ok_or(EngineError::NotImplemented("project_runtime_endpoint"))
    }
    fn display_name(&self) -> &'static str {
        "profile test"
    }
    fn capabilities(&self) -> &Capabilities {
        &self.caps
    }
    fn is_available(&self) -> bool {
        !self.resources.lock().unwrap().unavailable
    }
    fn list_running(&self, _: &Session) -> Result<Vec<AgentHandle>, EngineError> {
        self.list_running_all()
    }
    fn list_running_all(&self) -> Result<Vec<AgentHandle>, EngineError> {
        let r = self.resources.lock().unwrap();
        Ok(if r.running {
            r.handle.clone().into_iter().collect()
        } else {
            vec![]
        })
    }
    fn list_stopped(&self) -> Result<Vec<AgentHandle>, EngineError> {
        let r = self.resources.lock().unwrap();
        Ok(if !r.running && !r.unlisted {
            r.handle.clone().into_iter().collect()
        } else {
            vec![]
        })
    }
    fn list_running_with_name_prefix(&self, _: &str) -> Result<Vec<AgentHandle>, EngineError> {
        self.list_running_all()
    }
    fn list_all_with_name_prefix(&self, _: &str) -> Result<Vec<AgentHandle>, EngineError> {
        let r = self.resources.lock().unwrap();
        Ok(r.handle.clone().into_iter().collect())
    }
    fn list_all_with_label(&self, _: &str, _: &str) -> Result<Vec<AgentHandle>, EngineError> {
        let r = self.resources.lock().unwrap();
        Ok(r.handle.clone().into_iter().collect())
    }
    fn resource_label(&self, h: &AgentHandle, _: &str) -> Result<Option<String>, EngineError> {
        let r = self.resources.lock().unwrap();
        if r.vanished || r.handle.is_none() {
            return Err(EngineError::AgentNotFound { id: h.id.clone() });
        }
        Ok(r.label.clone())
    }
    fn stop(
        &self,
        _: &AgentHandle,
        _: &awman::engine::agent_runtime::StopRequest,
    ) -> Result<awman::engine::agent_runtime::StopOutcome, EngineError> {
        let mut r = self.resources.lock().unwrap();
        r.stops += 1;
        if r.stop_uncertain {
            return Err(EngineError::Other("shutdown uncertain".into()));
        }
        if r.disappear_on_stop {
            r.handle = None;
        }
        if r.replace_on_stop {
            let handle = r.handle.as_mut().unwrap();
            handle.started_at += awman_time::Duration::seconds(1);
            r.label = Some("replacement-execution".into());
        }
        r.running = false;
        Ok(awman::engine::agent_runtime::StopOutcome::Gone)
    }
    fn remove_agent_checked(
        &self,
        handle: &AgentHandle,
        execution: &str,
    ) -> Result<(), EngineError> {
        let mut r = self.resources.lock().unwrap();
        let Some(current) = r.handle.as_ref() else {
            return Ok(());
        };
        if r.running
            || current.started_at != handle.started_at
            || current.name != handle.name
            || r.label.as_deref() != Some(execution)
        {
            return Err(EngineError::Other("generation or owner changed".into()));
        }
        r.removes += 1;
        r.handle = None;
        Ok(())
    }
    fn remove_agent(&self, _: &str) -> Result<(), EngineError> {
        let mut r = self.resources.lock().unwrap();
        r.removes += 1;
        r.handle = None;
        Ok(())
    }
    fn stats(&self, _: &AgentHandle) -> Result<AgentStats, EngineError> {
        panic!("no stats")
    }
    fn attach(&self, _: &AgentHandle) -> Result<Box<dyn AgentInstance>, EngineError> {
        panic!("no attach")
    }
    fn build(
        &self,
        _: awman::engine::container::options::ResolvedContainerOptions,
    ) -> Result<Box<dyn AgentInstance>, EngineError> {
        panic!("no provider starts in lifecycle tests")
    }
    fn image_exists(&self, _: &str) -> Result<bool, EngineError> {
        Ok(true)
    }
    /// A building runtime reports image metadata; this journey never
    /// reads it.
    fn inspect_image(
        &self,
        _: &str,
    ) -> Result<Option<awman::engine::container::runtime::ImageMetadata>, EngineError> {
        panic!("no image inspection in this journey")
    }
    fn image_home_dir(&self, _: &str) -> Result<Option<String>, EngineError> {
        Ok(Some(self.home.lock().unwrap().clone()))
    }
    fn build_image(
        &self,
        _: &awman::engine::container::BuildRequest,
        _: &mut dyn FnMut(&str),
    ) -> Result<(), EngineError> {
        panic!("no build")
    }
}
pub(super) fn session(s: &TestSandbox) -> Session {
    Session::open_at_git_root(
        s.work(),
        s.work(),
        SessionOpenOptions {
            env: Some(crate::support::env_snapshot(s)),
            ..Default::default()
        },
    )
    .unwrap()
}
fn request(name: &str, id: Option<&str>) -> ProfileRequest {
    ProfileRequest::parse(Some(name), id).unwrap()
}
fn run() -> AgentRunOptions {
    AgentRunOptions {
        non_interactive: true,
        initial_prompt: Some("follow up".into()),
        ..Default::default()
    }
}
fn layout(session: &Session, name: &str) -> ProfileLayout {
    ProfileLayout::new(
        &DataPaths::from_env(session.env()).unwrap(),
        &ProfileRepoBinding::from_session(session).unwrap(),
        &AgentName::new("claude").unwrap(),
        &SettingsProfileName::parse(name).unwrap(),
    )
}
async fn start(session: &Session, name: &str, runtime: Arc<Runtime>) -> ProfileSession {
    enter(
        session,
        &AgentName::new("claude").unwrap(),
        &request(name, None),
        &run(),
        &first_party("claude").unwrap(),
        runtime,
    )
    .await
    .unwrap()
    .unwrap()
}
fn transcript(p: &ProfileSession, id: &str) {
    let dir = p
        .run_state()
        .run_dir
        .join(".claude/projects/workspace-tokenizer");
    create_private_dir(&dir).unwrap();
    std::fs::write(
        dir.join(format!("{id}.jsonl")),
        format!("{{\"sessionId\":\"{id}\",\"type\":\"assistant\"}}\n"),
    )
    .unwrap();
}
/// A run with a settings profile whose awman was killed, in the Docker with
/// this identity. Returns its execution.
pub(crate) async fn lost_profile_run(
    s: &TestSandbox,
    checkout: &std::path::Path,
    endpoint: &'static str,
) -> awman::data::ids::ExecutionId {
    let options = SessionOpenOptions {
        env: Some(crate::support::env_snapshot(s)),
        ..Default::default()
    };
    let session = Session::open_at_git_root(checkout.into(), checkout.into(), options).unwrap();
    let runtime = Runtime::named("docker");
    *runtime.endpoint.lock().unwrap() = Some(endpoint);
    let mut run = start(&session, "review", runtime).await;
    run.launch_attempted().unwrap();
    run.execution_id().clone()
}
#[tokio::test]
#[cfg(unix)] // settings profiles are unix-only
async fn contention_retention_two_profiles_under_one_home_and_exact_resume() {
    let s = TestSandbox::new();
    let session = session(&s);
    let runtime = Runtime::new();
    create_private_dir(&s.home().join(".claude")).unwrap();
    std::fs::write(
        s.home().join(".claude/settings.json"),
        r#"{"model":"first","permissions":{"deny":["Bash(rm *)"]},"env":{"TOKEN":"canary"}}"#,
    )
    .unwrap();
    let a = start(&session, "a", runtime.clone()).await;
    let b = start(&session, "b", runtime.clone()).await;
    assert_ne!(a.run_state().run_dir, b.run_state().run_dir);
    assert!(matches!(
        enter(
            &session,
            &AgentName::new("claude").unwrap(),
            &request("a", None),
            &run(),
            &first_party("claude").unwrap(),
            runtime.clone()
        )
        .await,
        Err(CommandError::SettingsProfileBusy(_))
    ));
    transcript(&a, "11111111-1111-4111-8111-111111111111");
    std::fs::write(
        a.run_state().run_dir.join(".claude/.credentials.json"),
        "credential-canary",
    )
    .unwrap();
    let m = a
        .leave(runtime.clone(), TurnStateAtExit::Complete)
        .await
        .unwrap();
    assert_eq!(m.state, ProfileState::Inactive, "cleanup: {:?}", m.cleanup);
    assert_eq!(m.native_sessions.len(), 1);
    b.leave(runtime.clone(), TurnStateAtExit::Unknown)
        .await
        .unwrap();
    let lease = layout(&session, "a")
        .try_lock(Duration::ZERO)
        .unwrap()
        .unwrap();
    let tree = lease.generation_tree(m.current_generation);
    assert!(!tree.join(".claude/.credentials.json").exists());
    let text = std::fs::read_to_string(tree.join(".claude/settings.json")).unwrap();
    assert!(!text.contains("canary"));
    assert!(text.contains("Bash(rm *)"));
    drop(lease);
    std::fs::write(
        s.home().join(".claude/settings.json"),
        r#"{"model":"changed"}"#,
    )
    .unwrap();
    let id = "11111111-1111-4111-8111-111111111111";
    let resumed = enter(
        &session,
        &AgentName::new("claude").unwrap(),
        &request("a", Some(id)),
        &run(),
        &first_party("claude").unwrap(),
        runtime.clone(),
    )
    .await
    .unwrap()
    .unwrap();
    assert!(
        std::fs::read_to_string(resumed.run_state().run_dir.join(".claude/settings.json"))
            .unwrap()
            .contains("first")
    );
    resumed
        .leave(runtime.clone(), TurnStateAtExit::Complete)
        .await
        .unwrap();
    assert!(matches!(
        enter(
            &session,
            &AgentName::new("claude").unwrap(),
            &request("b", Some(id)),
            &run(),
            &first_party("claude").unwrap(),
            runtime
        )
        .await,
        Err(CommandError::NativeSessionNotFound)
    ));
}
#[tokio::test]
#[cfg(unix)] // settings profiles are unix-only
async fn crash_free_lock_never_authorizes_a_second_writer_and_close_is_idempotent() {
    let s = TestSandbox::new();
    let session = session(&s);
    let runtime = Runtime::new();
    let p = start(&session, "review", runtime.clone()).await;
    let id = p.execution_id().clone();
    let name = format!("awman-profile-{}", id.as_str());
    {
        let mut r = runtime.resources.lock().unwrap();
        r.handle = Some(AgentHandle {
            id: "resource".into(),
            name,
            image_tag: "test".into(),
            started_at: awman_time::Utc::now(),
        });
        r.running = true;
        r.label = Some(id.as_str().into());
    }
    drop(p);
    assert!(matches!(
        enter(
            &session,
            &AgentName::new("claude").unwrap(),
            &request("review", None),
            &run(),
            &first_party("claude").unwrap(),
            runtime.clone()
        )
        .await,
        Err(CommandError::SettingsProfileBusy(_))
    ));
    assert_eq!(runtime.resources.lock().unwrap().stops, 0);
    let lease = layout(&session, "review")
        .try_lock(Duration::ZERO)
        .unwrap()
        .unwrap();
    let m = lease.read_manifest().unwrap().unwrap();
    assert_eq!(m.state, ProfileState::Closing);
    assert!(lease
        .remove_run_dir(&awman::data::ids::ExecutionId::new())
        .is_ok());
    let spec = first_party("claude").unwrap().profile_state.unwrap();
    let m = reconcile(
        &lease,
        m,
        ReconcileMode::StopOwned,
        runtime.clone(),
        &spec,
        TurnStateAtExit::Unknown,
    )
    .await
    .unwrap();
    assert_eq!(m.state, ProfileState::Inactive);
    assert_eq!(runtime.resources.lock().unwrap().stops, 1);
    let generation = m.current_generation;
    let again = reconcile(
        &lease,
        m,
        ReconcileMode::StopOwned,
        runtime.clone(),
        &spec,
        TurnStateAtExit::Unknown,
    )
    .await
    .unwrap();
    assert_eq!(again.current_generation, generation);
    assert_eq!(runtime.resources.lock().unwrap().stops, 1);
    lease.remove_profile().unwrap();
}
#[tokio::test]
#[cfg(unix)] // settings profiles are unix-only
async fn restart_after_cleanup_before_inactive_and_unavailable_runtime() {
    let s = TestSandbox::new();
    let session = session(&s);
    let runtime = Runtime::new();
    let p = start(&session, "review", runtime.clone()).await;
    let id = p.execution_id().clone();
    drop(p);
    let l = layout(&session, "review");
    let lease = l.try_lock(Duration::ZERO).unwrap().unwrap();
    let mut m = lease.read_manifest().unwrap().unwrap();
    m.state = ProfileState::Closing;
    lease.write_manifest(&m).unwrap();
    lease.remove_run_dir(&id).unwrap();
    drop(lease);
    runtime.resources.lock().unwrap().unavailable = true;
    assert!(enter(
        &session,
        &AgentName::new("claude").unwrap(),
        &request("review", None),
        &run(),
        &first_party("claude").unwrap(),
        runtime.clone()
    )
    .await
    .is_err());
    let lease = l.try_lock(Duration::ZERO).unwrap().unwrap();
    assert_eq!(
        lease.read_manifest().unwrap().unwrap().state,
        ProfileState::Closing
    );
    assert!(lease.remove_profile().is_err());
    runtime.resources.lock().unwrap().unavailable = false;
    let p = start(&session, "review", runtime.clone()).await;
    p.leave(runtime, TurnStateAtExit::Unknown).await.unwrap();
}

#[tokio::test]
#[cfg(unix)]
async fn retired_or_unknown_profile_runtime_never_proves_absence_or_allows_deletion() {
    for recorded in ["sbx", "docker-sbx-experimental", "unknown-future-runtime"] {
        let s = crate::support::sandbox("command::settings_profiles::retired_or_unknown_profile_runtime_never_proves_absence_or_allows_deletion");
        let session = session(&s);
        let runtime = Runtime::new();
        let profile = start(&session, "retired-owner", runtime.clone()).await;
        let id = profile.execution_id().clone();
        drop(profile);
        let l = layout(&session, "retired-owner");
        let mut lease = l.try_lock(Duration::ZERO).unwrap().unwrap();
        let mut manifest = lease.read_manifest().unwrap().unwrap();
        manifest.owner.as_mut().unwrap().runtime = recorded.into();
        lease.write_manifest(&manifest).unwrap();
        let run = lease.run_dir(&id);
        std::fs::write(run.join("retained-state"), "must survive").unwrap();
        // The currently selected runtime is empty and reachable. Its absence
        // evidence and cleanup operations have no authority over this owner.
        let selected = recorded_runtime(&session, &manifest, runtime.clone());
        assert_ne!(selected.runtime_name(), recorded);
        let spec = first_party("claude").unwrap().profile_state.unwrap();
        for mode in [ReconcileMode::VerifyOnly, ReconcileMode::StopOwned] {
            manifest = reconcile(
                &lease,
                manifest,
                mode,
                selected.clone(),
                &spec,
                TurnStateAtExit::Unknown,
            )
            .await
            .unwrap();
            assert_eq!(manifest.state, ProfileState::Closing);
            assert_eq!(manifest.owner.as_ref().unwrap().runtime, recorded);
            assert!(lease.remove_profile().is_err());
            lease = l.try_lock(Duration::ZERO).unwrap().unwrap();
            assert_eq!(
                std::fs::read_to_string(run.join("retained-state")).unwrap(),
                "must survive"
            );
        }
        // Removing a provider definition must not bypass the same boundary.
        let manifest =
            reconcile_retaining_previous(&lease, manifest, ReconcileMode::StopOwned, selected)
                .await
                .unwrap();
        assert_eq!(manifest.state, ProfileState::Closing);
        assert!(lease.remove_profile().is_err());
        let resources = runtime.resources.lock().unwrap();
        assert_eq!((resources.stops, resources.removes), (0, 0));
        drop(resources);
        s.finish();
    }
}

#[tokio::test]
#[cfg(unix)] // settings profiles are unix-only
async fn crash_after_generation_commit_never_reexports_partial_run_tree() {
    let s = TestSandbox::new();
    let session = session(&s);
    let runtime = Runtime::new();
    let p = start(&session, "review", runtime.clone()).await;
    let id = p.execution_id().clone();
    drop(p);
    let lease = layout(&session, "review")
        .try_lock(Duration::ZERO)
        .unwrap()
        .unwrap();
    let mut m = lease.read_manifest().unwrap().unwrap();
    let base_generation = m.owner.as_ref().unwrap().base_generation;
    let owner_name = m.owner.as_ref().unwrap().resource_name.clone();
    runtime.resources.lock().unwrap().handle = Some(AgentHandle {
        id: "resource".into(),
        name: owner_name,
        image_tag: "test".into(),
        started_at: awman_time::Utc::now(),
    });
    runtime.resources.lock().unwrap().label = Some(id.as_str().into());
    let next = m.current_generation + 1;
    m.current_generation = next;
    m.state = ProfileState::Closing;
    let stage = lease.begin_staging().unwrap();
    awman::data::fs::private_files::write_private_json_atomic(
        &stage.join("tree/complete.jsonl"),
        &"complete history",
        || Ok(()),
    )
    .unwrap();
    awman::data::fs::private_files::write_private_json_atomic(
        &stage.join("snapshot.json"),
        &serde_json::json!({}),
        || Ok(()),
    )
    .unwrap();
    lease.publish(stage, &m).unwrap();
    // Model a crash partway through recursive cleanup after publication.
    let partial = lease.run_dir(&id).join(".claude/partial.jsonl");
    std::fs::write(&partial, "partial").unwrap();
    std::fs::remove_file(partial).unwrap();
    let spec = first_party("claude").unwrap().profile_state.unwrap();
    let recovered = reconcile(
        &lease,
        lease.read_manifest().unwrap().unwrap(),
        ReconcileMode::StopOwned,
        runtime,
        &spec,
        TurnStateAtExit::Unknown,
    )
    .await
    .unwrap();
    assert_eq!(recovered.current_generation, next);
    assert!(recovered.current_generation > base_generation);
    assert_eq!(
        recovered.state,
        ProfileState::Inactive,
        "cleanup: {:?}",
        recovered.cleanup
    );
    assert!(!lease.run_dir(&id).exists());
    assert!(lease.generation_tree(next).join("complete.jsonl").exists());
}

#[tokio::test]
#[cfg(unix)] // settings profiles are unix-only
async fn runtime_listing_miss_keeps_profile_closing() {
    let s = TestSandbox::new();
    let session = session(&s);
    let runtime = Runtime::new();
    let p = start(&session, "review", runtime.clone()).await;
    let id = p.execution_id().clone();
    runtime.resources.lock().unwrap().handle = Some(AgentHandle {
        id: "backend-id".into(),
        name: "runtime-renamed-resource".into(),
        image_tag: "test".into(),
        started_at: awman_time::Utc::now(),
    });
    runtime.resources.lock().unwrap().label = Some(id.as_str().into());
    runtime.resources.lock().unwrap().running = true;
    drop(p);
    let lease = layout(&session, "review")
        .try_lock(Duration::ZERO)
        .unwrap()
        .unwrap();
    let spec = first_party("claude").unwrap().profile_state.unwrap();
    let m = reconcile(
        &lease,
        lease.read_manifest().unwrap().unwrap(),
        ReconcileMode::VerifyOnly,
        runtime.clone(),
        &spec,
        TurnStateAtExit::Unknown,
    )
    .await
    .unwrap();
    assert_eq!(m.state, ProfileState::Closing);
    assert_eq!(m.cleanup.unwrap().reason, CleanupReason::LivenessUnknown);
    assert_eq!(runtime.resources.lock().unwrap().stops, 0);
}

/// Another execution's container, removed between the listing and its
/// inspect, says nothing about this execution: the finished run still closes.
#[tokio::test]
#[cfg(unix)] // settings profiles are unix-only
async fn a_resource_that_vanishes_after_its_listing_does_not_fail_the_close() {
    let s = TestSandbox::new();
    let session = session(&s);
    let runtime = Runtime::new();
    let p = start(&session, "review", runtime.clone()).await;
    {
        let mut r = runtime.resources.lock().unwrap();
        r.handle = Some(AgentHandle {
            id: "another-agent".into(),
            name: "another-agent".into(),
            image_tag: "test".into(),
            started_at: awman_time::Utc::now(),
        });
        r.vanished = true;
    }
    drop(p);
    let lease = layout(&session, "review")
        .try_lock(Duration::ZERO)
        .unwrap()
        .unwrap();
    let spec = first_party("claude").unwrap().profile_state.unwrap();
    let m = reconcile(
        &lease,
        lease.read_manifest().unwrap().unwrap(),
        ReconcileMode::StopOwned,
        runtime.clone(),
        &spec,
        TurnStateAtExit::Unknown,
    )
    .await
    .unwrap();
    assert_eq!(m.state, ProfileState::Inactive, "{:?}", m.cleanup);
    assert_eq!(runtime.resources.lock().unwrap().stops, 0);
}

#[tokio::test]
#[cfg(unix)] // settings profiles are unix-only
async fn missing_definition_close_keeps_previous_generation() {
    let s = TestSandbox::new();
    let session = session(&s);
    let runtime = Runtime::new();
    let p = start(&session, "review", runtime.clone()).await;
    let id = p.execution_id().clone();
    let owner_name = format!("awman-profile-{}", id.as_str());
    runtime.resources.lock().unwrap().handle = Some(AgentHandle {
        id: "resource".into(),
        name: owner_name,
        image_tag: "test".into(),
        started_at: awman_time::Utc::now(),
    });
    runtime.resources.lock().unwrap().label = Some(id.as_str().into());
    drop(p);
    let lease = layout(&session, "review")
        .try_lock(Duration::ZERO)
        .unwrap()
        .unwrap();
    let m = reconcile_retaining_previous(
        &lease,
        lease.read_manifest().unwrap().unwrap(),
        ReconcileMode::StopOwned,
        runtime,
    )
    .await
    .unwrap();
    assert_eq!(m.state, ProfileState::Inactive);
    assert_eq!(m.current_generation, 1);
    assert!(matches!(
        m.last_publication.unwrap().status,
        PublicationStatus::RetainedPrevious
    ));
    assert!(!lease.run_dir(&id).exists());
}

#[cfg(unix)]
#[tokio::test]
async fn unsafe_unrelated_profile_directory_does_not_block_admission() {
    let s = TestSandbox::new();
    let session = session(&s);
    let paths = DataPaths::from_env(session.env()).unwrap();
    let root = paths.agent_profiles_dir(session.git_root());
    create_private_dir(&root).unwrap();
    let outside = s.tmp().join("foreign-profile-state");
    std::fs::create_dir_all(&outside).unwrap();
    std::os::unix::fs::symlink(outside, root.join("codex")).unwrap();
    let runtime = Runtime::new();
    let p = enter(
        &session,
        &AgentName::new("claude").unwrap(),
        &request("review", None),
        &run(),
        &first_party("claude").unwrap(),
        runtime.clone(),
    )
    .await
    .unwrap()
    .unwrap();
    p.leave(runtime, TurnStateAtExit::Unknown).await.unwrap();
}

#[test]
#[cfg(unix)] // settings profiles are unix-only
fn native_ids_are_taken_only_from_provider_transcript_paths() {
    let s = TestSandbox::new();
    let root = s.tmp().join("history-tree");
    let claude = first_party("claude").unwrap().profile_state.unwrap();
    let project = root.join(".claude/projects/project");
    std::fs::create_dir_all(&project).unwrap();
    let id = "11111111-1111-4111-8111-111111111111";
    std::fs::write(
        root.join(".claude/history.jsonl"),
        format!("{{\"sessionId\":\"{id}\"}}\n"),
    )
    .unwrap();
    std::fs::write(
        project.join(format!("{id}.jsonl")),
        "{\"type\":\"user\",\"message\":{}}\n",
    )
    .unwrap();
    assert_eq!(claude.list_sessions(&root).unwrap()[0].as_str(), id);

    let cursor = first_party("cursor").unwrap().profile_state.unwrap();
    let workspace = root.join(".cursor/chats/22222222-2222-4222-8222-222222222222");
    let chat_id = "33333333-3333-4333-8333-333333333333";
    std::fs::create_dir_all(workspace.join(chat_id)).unwrap();
    std::fs::write(workspace.join(chat_id).join("store.db"), b"opaque database").unwrap();
    assert_eq!(cursor.list_sessions(&root).unwrap()[0].as_str(), chat_id);

    let opencode = first_party("opencode").unwrap().profile_state.unwrap();
    let storage = root.join(".local/share/opencode/storage");
    std::fs::create_dir_all(storage.join("message")).unwrap();
    std::fs::create_dir_all(storage.join("session/project")).unwrap();
    std::fs::write(
        storage.join("message/not-a-session.json"),
        "{\"id\":\"wrong\"}\n",
    )
    .unwrap();
    std::fs::write(
        storage.join("session/project/ses_exact.json"),
        "{\"id\":\"message-id\",\"sessionID\":\"ses_exact\"}\n",
    )
    .unwrap();
    assert_eq!(
        opencode.list_sessions(&root).unwrap()[0].as_str(),
        "ses_exact"
    );
}
#[tokio::test]
#[cfg(unix)] // settings profiles are unix-only
async fn rejected_snapshot_stays_closing_until_explicit_close_retains_previous() {
    let s = TestSandbox::new();
    let session = session(&s);
    let runtime = Runtime::new();
    let p = start(&session, "review", runtime.clone()).await;
    std::fs::write(
        p.run_state().run_dir.join(".claude/settings.json"),
        r#"{"permissions":{"deny":"unknown shape"}}"#,
    )
    .unwrap();
    let m = p
        .leave(runtime.clone(), TurnStateAtExit::Unknown)
        .await
        .unwrap();
    assert_eq!(m.state, ProfileState::Closing);
    assert_eq!(m.current_generation, 1);
    let lease = layout(&session, "review")
        .try_lock(Duration::ZERO)
        .unwrap()
        .unwrap();
    let spec = first_party("claude").unwrap().profile_state.unwrap();
    let m = reconcile(
        &lease,
        m,
        ReconcileMode::StopOwned,
        runtime,
        &spec,
        TurnStateAtExit::Unknown,
    )
    .await
    .unwrap();
    assert_eq!(m.state, ProfileState::Inactive);
    assert!(matches!(
        m.last_publication.unwrap().status,
        PublicationStatus::RetainedPrevious
    ));
    lease.remove_profile().unwrap();
}

#[cfg(unix)]
#[tokio::test]
async fn explicit_close_retains_previous_and_removes_guest_planted_special_file() {
    let s = TestSandbox::new();
    let session = session(&s);
    let runtime = Runtime::new();
    let p = start(&session, "review", runtime.clone()).await;
    let id = p.execution_id().clone();
    let owner_name = format!("awman-profile-{}", id.as_str());
    runtime.resources.lock().unwrap().handle = Some(AgentHandle {
        id: "resource".into(),
        name: owner_name,
        image_tag: "test".into(),
        started_at: awman_time::Utc::now(),
    });
    runtime.resources.lock().unwrap().label = Some(id.as_str().into());
    let credential = p.run_state().run_dir.join(".claude/.credentials.json");
    std::fs::write(&credential, "private token").unwrap();
    let special = p
        .run_state()
        .run_dir
        .join(".claude/projects/project/history-entry");
    std::fs::create_dir_all(special.parent().unwrap()).unwrap();
    #[cfg(unix)]
    if unsafe { libc::geteuid() } != 0 {
        use std::os::unix::fs::PermissionsExt;
        let unreadable = special.parent().unwrap().join("unreadable.jsonl");
        std::fs::write(&unreadable, "{}\n").unwrap();
        std::fs::set_permissions(&unreadable, std::fs::Permissions::from_mode(0o0)).unwrap();
    }
    use std::os::unix::ffi::OsStrExt;
    let special_c = std::ffi::CString::new(special.as_os_str().as_bytes()).unwrap();
    assert_eq!(unsafe { libc::mkfifo(special_c.as_ptr(), 0o600) }, 0);
    let m = p
        .leave(runtime.clone(), TurnStateAtExit::Unknown)
        .await
        .unwrap();
    assert_eq!(m.state, ProfileState::Closing);
    let lease = layout(&session, "review")
        .try_lock(Duration::ZERO)
        .unwrap()
        .unwrap();
    let spec = first_party("claude").unwrap().profile_state.unwrap();
    let m = reconcile(
        &lease,
        m,
        ReconcileMode::StopOwned,
        runtime,
        &spec,
        TurnStateAtExit::Unknown,
    )
    .await
    .unwrap();
    assert_eq!(m.state, ProfileState::Inactive);
    assert_eq!(m.current_generation, 1);
    assert!(matches!(
        m.last_publication.unwrap().status,
        PublicationStatus::RetainedPrevious
    ));
    assert!(!lease.run_dir(&id).exists());
}
#[tokio::test]
#[cfg(unix)] // settings profiles are unix-only
async fn reused_resource_identity_is_left_alone_and_close_delete_launch_contend() {
    let s = TestSandbox::new();
    let session = session(&s);
    let runtime = Runtime::new();
    let p = start(&session, "review", runtime.clone()).await;
    let id = p.execution_id().clone();
    drop(p);
    {
        let mut r = runtime.resources.lock().unwrap();
        r.handle = Some(AgentHandle {
            id: "other".into(),
            name: format!("awman-profile-{}", id.as_str()),
            image_tag: "test".into(),
            started_at: awman_time::Utc::now(),
        });
        r.running = true;
        r.label = Some("another-execution".into());
    }
    let l = layout(&session, "review");
    let lease = l.try_lock(Duration::ZERO).unwrap().unwrap();
    let m = lease.read_manifest().unwrap().unwrap();
    let spec = first_party("claude").unwrap().profile_state.unwrap();
    let concurrent = l.clone();
    assert!(
        std::thread::spawn(move || concurrent.try_lock(Duration::ZERO).unwrap().is_none())
            .join()
            .unwrap()
    );
    let m = reconcile(
        &lease,
        m,
        ReconcileMode::StopOwned,
        runtime.clone(),
        &spec,
        TurnStateAtExit::Unknown,
    )
    .await
    .unwrap();
    assert_eq!(m.state, ProfileState::Inactive);
    assert_eq!(runtime.resources.lock().unwrap().stops, 0);
    assert_eq!(runtime.resources.lock().unwrap().removes, 0);
    lease.remove_profile().unwrap();
}
#[test]
fn usage_requires_profile_and_unknown_native_flag_is_not_an_alias() {
    assert!(ProfileRequest::parse(None, Some("id")).is_err());
    assert!(awman::command::dispatch::catalogue::CommandCatalogue::get()
        .parse_raw_args(&["chat"], &["--native-session".into(), "id".into()])
        .is_err());
    assert!(NativeSessionId::parse("exact-id").is_ok());
}

fn engines(
    s: &TestSandbox,
    session: &Session,
    runtime: Arc<Runtime>,
) -> awman::command::dispatch::Engines {
    use awman::{
        data::{
            fs::{ApiPaths, AuthPathResolver},
            WorkflowStateStore,
        },
        engine::{agent::AgentEngine, auth::AuthEngine, git::GitEngine, overlay::OverlayEngine},
    };
    let auth = AuthPathResolver::at_home(s.home());
    let overlay = Arc::new(OverlayEngine::with_auth_resolver(auth.clone()));
    let env = session.env().clone();
    awman::command::dispatch::Engines {
        runtime: runtime.clone(),
        container_runtime: None,
        git_engine: Arc::new(GitEngine::with_env(env.clone())),
        overlay_engine: overlay.clone(),
        auth_engine: Arc::new(AuthEngine::with_paths(
            auth,
            ApiPaths::from_env(&env).unwrap(),
        )),
        agent_engine: Arc::new(AgentEngine::new(overlay, runtime)),
        workflow_state_store: Arc::new(WorkflowStateStore::new(session)),
        credential_monitor: None,
        global_config: Arc::new(Default::default()),
        ephemeral_secrets: Arc::new(Default::default()),
        lease_workflow_review: None,
    }
}
async fn profile_command(
    session: &Session,
    engines: &awman::command::dispatch::Engines,
    action: &str,
    args: &[&str],
) -> Result<serde_json::Value, CommandError> {
    use awman::{
        command::{commands::api_server::event_bus::EventBus, dispatch::Dispatch},
        frontend::api::command_frontend::ApiDispatchFrontend,
    };
    let path = ["agents", "profile", action];
    let args = args.iter().map(|s| s.to_string()).collect::<Vec<_>>();
    let bus = EventBus::new(128);
    let frontend = ApiDispatchFrontend::new(&path.join(" "), &args, bus.sender());
    let outcome = Dispatch::new(
        frontend,
        Arc::new(tokio::sync::RwLock::new(session.clone())),
        engines.clone(),
    )
    .with_profile_owner(true)
    .run_command(&path)
    .await?;
    Ok(serde_json::to_value(outcome).unwrap())
}
#[tokio::test]
#[cfg(unix)] // settings profiles are unix-only
async fn profile_commands_are_image_independent_and_close_delete_launch_serialize() {
    let s = TestSandbox::new();
    let session = session(&s);
    let runtime = Runtime::new();
    let engines = engines(&s, &session, runtime.clone());
    let p = start(&session, "review", runtime.clone()).await;
    let agent = AgentName::new("claude").unwrap();
    let req = request("review", None);
    let options = run();
    let def = first_party("claude").unwrap();
    let (close, delete, launch) = tokio::join!(
        profile_command(
            &session,
            &engines,
            "close",
            &["review", "--agent", "claude"]
        ),
        profile_command(
            &session,
            &engines,
            "delete",
            &["review", "--agent", "claude", "--yes"]
        ),
        enter(&session, &agent, &req, &options, &def, runtime.clone())
    );
    assert!(matches!(close, Err(CommandError::SettingsProfileBusy(_))));
    assert!(matches!(delete, Err(CommandError::SettingsProfileBusy(_))));
    assert!(matches!(launch, Err(CommandError::SettingsProfileBusy(_))));
    p.leave(runtime.clone(), TurnStateAtExit::Unknown)
        .await
        .unwrap();
    runtime.resources.lock().unwrap().unavailable = true;
    let list = profile_command(&session, &engines, "list", &[])
        .await
        .unwrap()
        .to_string();
    assert!(list.contains("review"));
    assert!(!list.contains("root_sha256"));
    assert!(!list.contains(s.home().to_string_lossy().as_ref()));
    let close = profile_command(
        &session,
        &engines,
        "close",
        &["review", "--agent", "claude"],
    )
    .await
    .unwrap()
    .to_string();
    assert!(close.contains("unchanged"));
    assert!(close.contains("inactive"));
    assert!(profile_command(
        &session,
        &engines,
        "delete",
        &["review", "--agent", "claude"]
    )
    .await
    .is_err());
    let deleted = profile_command(
        &session,
        &engines,
        "delete",
        &["review", "--agent", "claude", "--yes"],
    )
    .await
    .unwrap()
    .to_string();
    assert!(deleted.contains("deleted"));
    assert!(!layout(&session, "review").root().exists());
}
#[tokio::test]
async fn profile_api_admission_requires_authenticated_local_owner() {
    use awman::{
        command::commands::api_server::admission::CommandSubmission,
        data::{
            daemon_state::{CommandListener, CommandRequestContext},
            fs::api_labels::Labels,
        },
    };
    let s = crate::support::sandbox(
        "command::settings_profiles::profile_api_admission_requires_authenticated_local_owner",
    );
    let fixture = super::support::AdmissionFixture::new(&s);
    let command = || CommandSubmission {
        secrets: None,
        allow_remote_input: false,
        on_restart: None,
        lease_epoch: None,
        interaction: None,
        subcommand: "agents profile list".into(),
        args: vec![],
        labels: Labels::empty(),
        work_item: None,
    };
    let refused = fixture
        .admission
        .admit_session(fixture.local(&s), Some(command()), false, None)
        .await;
    assert!(refused.is_err());
    let context = CommandRequestContext {
        profile_owner: true,
        direct: true,
        listener: CommandListener::Local,
        ..Default::default()
    };
    let admitted = fixture
        .admission
        .clone()
        .with_request_context(context.clone())
        .admit_session(fixture.local(&s), Some(command()), false, None)
        .await
        .unwrap();
    let record = fixture
        .store
        .list_commands_for_session(&admitted.session_id, 10)
        .unwrap();
    assert_eq!(record.len(), 1);
    assert!(awman::data::fs::agent_profiles::command_owner(
        &fixture.paths,
        &admitted.session_id,
        &record[0].id
    )
    .unwrap());
    fixture
        .store
        .update_setup_status(
            &admitted.session_id,
            awman::data::session_setup_event::SessionSetupStatus::Ready,
        )
        .unwrap();
    let native = CommandSubmission {
        subcommand: "exec prompt".into(),
        args: vec![
            "--settings-profile".into(),
            "review".into(),
            "--agent-session".into(),
            "provider-exact-id".into(),
            "follow-up".into(),
        ],
        ..command()
    };
    let projected = fixture
        .admission
        .clone()
        .with_request_context(context.clone())
        .admit_command(&admitted.session_id, native, None)
        .await
        .unwrap();
    assert_eq!(
        projected.flags_applied["agent_session"],
        "provider-exact-id"
    );
    assert_eq!(projected.flags_applied["settings_profile"], "review");
    assert_ne!(
        projected.flags_applied["agent_session"],
        admitted.session_id
    );
    let network = CommandRequestContext {
        listener: CommandListener::Network,
        ..context
    };
    assert!(fixture
        .admission
        .clone()
        .with_request_context(network)
        .admit_session(fixture.local(&s), Some(command()), false, None)
        .await
        .is_err());
    let smuggled = CommandSubmission {
        args: vec!["--settings-profile".into(), "review".into(), "task".into()],
        subcommand: "exec prompt".into(),
        ..command()
    };
    assert!(fixture
        .admission
        .admit_session(fixture.local(&s), Some(smuggled), false, None)
        .await
        .is_err());
}
#[tokio::test]
#[cfg(unix)] // settings profiles are unix-only
async fn identity_mismatch_never_publishes_a_replacement_conversation() {
    let s = TestSandbox::new();
    let session = session(&s);
    let runtime = Runtime::new();
    let p = start(&session, "review", runtime.clone()).await;
    let id = "11111111-1111-4111-8111-111111111111";
    transcript(&p, id);
    p.leave(runtime.clone(), TurnStateAtExit::Complete)
        .await
        .unwrap();
    let mut resumed = enter(
        &session,
        &AgentName::new("claude").unwrap(),
        &request("review", Some(id)),
        &run(),
        &first_party("claude").unwrap(),
        runtime.clone(),
    )
    .await
    .unwrap()
    .unwrap();
    let wrong = "22222222-2222-4222-8222-222222222222";
    transcript(&resumed, wrong);
    assert!(resumed
        .observe_native_session(NativeSessionId::parse(wrong).unwrap())
        .is_err());
    let rejected = resumed.run_state().run_dir;
    let m = resumed
        .leave(runtime, TurnStateAtExit::Unknown)
        .await
        .unwrap();
    // The container is gone, so the profile is free with its earlier history.
    assert_eq!(m.state, ProfileState::Inactive, "{:?}", m.cleanup);
    assert!(!rejected.exists());
    assert!(matches!(
        m.last_publication.unwrap().status,
        PublicationStatus::RetainedPrevious
    ));
    assert_eq!(m.native_sessions.len(), 1);
    assert_eq!(m.native_sessions[0].id.as_str(), id);
}

async fn resume(
    session: &Session,
    id: &str,
    runtime: Arc<dyn AgentRuntimeEngine>,
) -> Result<Option<ProfileSession>, CommandError> {
    enter(
        session,
        &AgentName::new("claude").unwrap(),
        &request("review", Some(id)),
        &run(),
        &first_party("claude").unwrap(),
        runtime,
    )
    .await
}
/// A resumed run stopped before its agent confirmed the conversation stays
/// locked while its container may still run, and the next run is accepted
/// once it is gone.
#[tokio::test]
#[cfg(unix)] // settings profiles are unix-only
async fn an_unconfirmed_resume_stays_locked_until_its_container_is_gone() {
    let id = "11111111-1111-4111-8111-111111111111";
    for case in ["running", "created, not started", "runtime unavailable"] {
        let s = TestSandbox::new();
        let session = session(&s);
        let runtime = Runtime::new();
        let p = start(&session, "review", runtime.clone()).await;
        transcript(&p, id);
        p.leave(runtime.clone(), TurnStateAtExit::Complete)
            .await
            .unwrap();
        let mut p = resume(&session, id, runtime.clone())
            .await
            .unwrap()
            .unwrap();
        let run_dir = p.run_state().run_dir;
        let name = format!("awman-profile-{}", p.execution_id().as_str());
        {
            let mut r = runtime.resources.lock().unwrap();
            r.label = Some(p.execution_id().as_str().into());
            r.handle = Some(AgentHandle {
                id: name.clone(),
                name,
                image_tag: "test".into(),
                started_at: awman_time::Utc::now(),
            });
            r.running = case == "running";
            r.unlisted = case == "created, not started";
            r.unavailable = case == "runtime unavailable";
        }
        p.reject_native_identity().unwrap();
        let m = p
            .leave(runtime.clone(), TurnStateAtExit::Interrupted)
            .await
            .unwrap();
        assert_eq!(m.state, ProfileState::Closing, "{case}");
        assert!(
            matches!(
                resume(&session, id, runtime.clone()).await,
                Err(CommandError::SettingsProfileBusy(_))
            ),
            "{case}"
        );
        assert!(run_dir.exists(), "{case}");
        {
            let mut r = runtime.resources.lock().unwrap();
            assert_eq!((r.stops, r.removes), (0, 0), "{case}");
            r.handle = None;
            r.running = false;
            r.unavailable = false;
        }
        let p = resume(&session, id, runtime.clone())
            .await
            .unwrap()
            .expect(case);
        assert!(!run_dir.exists(), "{case}");
        p.leave(runtime.clone(), TurnStateAtExit::Complete)
            .await
            .unwrap();
    }
}

/// The whole command against the production Docker backend: an agent that ends
/// without a line of output fails its own run and leaves the profile usable.
#[tokio::test(flavor = "multi_thread")]
#[cfg(unix)] // settings profiles are unix-only
async fn a_resumed_run_that_ends_before_its_first_line_leaves_the_profile_usable() {
    use awman::command::{
        commands::{
            api_server::event_bus::EventBus,
            exec_prompt::{ExecPromptCommand, ExecPromptCommandFlags},
            Command,
        },
        dispatch::Engines,
        launch::SessionLaunchFlags,
    };
    use awman::frontend::api::command_frontend::ApiDispatchFrontend;
    let world = super::project::journeys::World::new(
        "command::settings_profiles::a_resumed_run_that_ends_before_its_first_line_leaves_the_profile_usable",
    );
    std::fs::write(world.api.join(".awman/Dockerfile.claude"), "FROM scratch\n").unwrap();
    world.docker.on(&["info"]).stdout("daemon-a\n");
    let session = world.default_session(&world.api);
    let engines = Engines::build(&session).unwrap();
    let id = "11111111-1111-4111-8111-111111111111";
    let p = enter(
        &session,
        &AgentName::new("claude").unwrap(),
        &request("review", None),
        &run(),
        &first_party("claude").unwrap(),
        engines.runtime.clone(),
    )
    .await
    .unwrap()
    .unwrap();
    transcript(&p, id);
    p.leave(engines.runtime.clone(), TurnStateAtExit::Complete)
        .await
        .unwrap();
    // No container is left once `docker run` has ended.
    world
        .docker
        .on(&["inspect"])
        .stderr("no such object\n")
        .exit(1);
    for (attempt, exit) in [(1, 0), (2, 137), (3, 0)] {
        world.docker.on(&["run"]).exit(exit);
        let flags = ExecPromptCommandFlags {
            prompt: Some("follow up".into()),
            session: SessionLaunchFlags {
                agent: Some("claude".into()),
                non_interactive: true,
                profile: request("review", Some(id)),
                ..Default::default()
            },
            ..Default::default()
        };
        let error = ExecPromptCommand::new(flags, engines.clone(), session.clone())
            .run_with_frontend(Box::new(ApiDispatchFrontend::new(
                "exec prompt",
                &[],
                EventBus::new(128).sender(),
            )))
            .await
            .unwrap_err();
        assert!(
            matches!(error, CommandError::NativeSessionNotFound),
            "run {attempt}: {error}"
        );
        let launches = world.docker.calls();
        let launches: Vec<_> = launches.iter().filter(|c| c.argv[0] == "run").collect();
        assert_eq!(launches.len(), attempt, "run {attempt} reached Docker");
        assert!(launches[attempt - 1].argv.iter().any(|arg| arg == id));
        let lease = layout(&session, "review")
            .try_lock(Duration::ZERO)
            .unwrap()
            .unwrap();
        let m = lease.read_manifest().unwrap().unwrap();
        assert_eq!(m.state, ProfileState::Inactive, "{:?}", m.cleanup);
    }
}

/// Cancel a resumed run whose `docker run` creates no container and does not
/// return before the deadline.
#[cfg(unix)] // settings profiles are unix-only
async fn cancel_a_held_resume(
    test: &'static str,
    client_ends_late: bool,
) -> (
    super::project::journeys::World,
    Session,
    Arc<dyn AgentRuntimeEngine>,
) {
    use awman::command::{
        commands::{
            api_server::event_bus::EventBus,
            exec_prompt::{ExecPromptCommand, ExecPromptCommandFlags},
            Command,
        },
        dispatch::Engines,
        launch::SessionLaunchFlags,
    };
    use awman::data::automation::AutomationMode;
    use awman::frontend::api::command_frontend::ApiDispatchFrontend;
    let world = super::project::journeys::World::new(test);
    awman_test_support::fixtures::ConfigTree::new()
        .global(serde_json::json!({
            "runtime": {"kind": "docker"},
            "agents": {
                "auth": {"refresh": {"enabled": false}},
                "automation": {"cancelTimeout": "3s", "outputDrainTimeout": "1s"}
            }
        }))
        .write(&world.s, None);
    std::fs::write(world.api.join(".awman/Dockerfile.claude"), "FROM scratch\n").unwrap();
    world.docker.on(&["info"]).stdout("daemon-a\n");
    let session = world.default_session(&world.api);
    let engines = Engines::build(&session).unwrap();
    let runtime: Arc<dyn AgentRuntimeEngine> = engines.runtime.clone();
    let id = "11111111-1111-4111-8111-111111111111";
    let p = enter(
        &session,
        &AgentName::new("claude").unwrap(),
        &request("review", None),
        &run(),
        &first_party("claude").unwrap(),
        runtime.clone(),
    )
    .await
    .unwrap()
    .unwrap();
    transcript(&p, id);
    p.leave(runtime.clone(), TurnStateAtExit::Complete)
        .await
        .unwrap();
    // The container does not exist yet, and `docker run` has not returned.
    world
        .docker
        .on(&["inspect"])
        .stderr("no such object\n")
        .exit(1);
    world.docker.on(&["run"]).hold_until_released();
    let cancel = tokio_util::sync::CancellationToken::new();
    let flags = ExecPromptCommandFlags {
        prompt: Some("follow up".into()),
        session: SessionLaunchFlags {
            agent: Some("claude".into()),
            non_interactive: true,
            automation: Some(AutomationMode::Auto),
            profile: request("review", Some(id)),
            cancel: cancel.clone(),
            ..Default::default()
        },
        ..Default::default()
    };
    let bus = EventBus::new(128);
    let mut events = bus.subscribe_log();
    let docker = world.docker.clone();
    let cancelling = tokio::task::spawn_blocking(move || {
        docker.wait_until_held(Duration::from_secs(60));
        cancel.cancel();
        if client_ends_late {
            let reported =
                |event| format!("{event:?}").contains("before the cancellation deadline");
            while !reported(events.blocking_recv().expect("the deadline is reported")) {}
            docker.release();
        }
    });
    let result = ExecPromptCommand::new(flags, engines.clone(), session.clone())
        .run_with_frontend(Box::new(ApiDispatchFrontend::new(
            "exec prompt",
            &[],
            bus.sender(),
        )))
        .await;
    cancelling.await.unwrap();
    assert!(result.is_err());
    (world, session, runtime)
}

/// The client ended after the deadline but before the run's end, so nothing
/// can start its container any more.
#[tokio::test(flavor = "multi_thread")]
#[cfg(unix)] // settings profiles are unix-only
async fn a_runtime_client_that_ends_after_the_deadline_releases_the_profile() {
    let (_world, session, runtime) = cancel_a_held_resume(
        "command::settings_profiles::a_runtime_client_that_ends_after_the_deadline_releases_the_profile",
        true,
    )
    .await;
    let id = "11111111-1111-4111-8111-111111111111";
    assert!(resume(&session, id, runtime).await.unwrap().is_some());
}

/// A cancel that reaches its deadline while the runtime client is still
/// creating the container finds no container, yet one may still start. The
/// profile stays locked until the next recovery has ended that client.
#[tokio::test(flavor = "multi_thread")]
#[cfg(unix)] // settings profiles are unix-only
async fn a_cancel_keeps_the_profile_locked_until_the_runtime_client_is_ended() {
    let id = "11111111-1111-4111-8111-111111111111";
    let (world, session, runtime) = cancel_a_held_resume(
        "command::settings_profiles::a_cancel_keeps_the_profile_locked_until_the_runtime_client_is_ended",
        false,
    )
    .await;
    let lease = layout(&session, "review")
        .try_lock(Duration::ZERO)
        .unwrap()
        .unwrap();
    let m = lease.read_manifest().unwrap().unwrap();
    drop(lease);
    assert_eq!(m.state, ProfileState::Closing);
    let owner = m.owner.unwrap();
    assert!(owner.native_identity_rejected && owner.stop_unconfirmed && owner.launch_attempted);
    assert_eq!(owner.runtime_endpoint.as_deref(), Some("docker:daemon-a"));
    // Nobody releases `docker run`: the next launch ends it, still finds no
    // container, and only then takes the profile.
    assert!(resume(&session, id, runtime).await.unwrap().is_some());
    world.docker.release();
}

/// A cancelled run's container that was seen once is gone when no lookup finds
/// it any more: the profile needs no `agents profile close`.
#[tokio::test]
#[cfg(unix)] // settings profiles are unix-only
async fn an_unconfirmed_stop_is_settled_once_its_container_was_seen() {
    let id = "11111111-1111-4111-8111-111111111111";
    for unlisted in [false, true] {
        let s = TestSandbox::new();
        let session = session(&s);
        let runtime = Runtime::new();
        let mut p = rejected_resume(&session, id, &runtime).await;
        p.stop_unconfirmed().unwrap();
        {
            let mut r = runtime.resources.lock().unwrap();
            r.running = !unlisted;
            r.unlisted = unlisted;
        }
        let m = p
            .leave(runtime.clone(), TurnStateAtExit::Interrupted)
            .await
            .unwrap();
        assert_eq!(m.state, ProfileState::Closing, "unlisted: {unlisted}");
        assert!(!m.owner.unwrap().stop_unconfirmed, "unlisted: {unlisted}");
        runtime.resources.lock().unwrap().handle = None;
        assert!(resume(&session, id, runtime).await.unwrap().is_some());
    }
}

/// `agents profile close` removes a container that was created and never
/// started, which no listing shows, and keeps the profile while it cannot.
#[tokio::test]
#[cfg(unix)] // settings profiles are unix-only
async fn closing_a_profile_removes_a_container_that_never_started() {
    let id = "11111111-1111-4111-8111-111111111111";
    for removed in [true, false] {
        let s = TestSandbox::new();
        let session = session(&s);
        let runtime = Runtime::new();
        let p = rejected_resume(&session, id, &runtime).await;
        {
            let mut r = runtime.resources.lock().unwrap();
            r.unlisted = true;
            r.disappear_on_stop = removed;
        }
        let m = p
            .leave(runtime.clone(), TurnStateAtExit::Interrupted)
            .await
            .unwrap();
        assert_eq!(m.state, ProfileState::Closing);
        let l = layout(&session, "review");
        let lease = l.try_lock(Duration::ZERO).unwrap().unwrap();
        let m = reconcile(
            &lease,
            m,
            ReconcileMode::StopOwned,
            runtime.clone(),
            &first_party("claude").unwrap().profile_state.unwrap(),
            TurnStateAtExit::Unknown,
        )
        .await
        .unwrap();
        let expected = if removed {
            ProfileState::Inactive
        } else {
            ProfileState::Closing
        };
        assert_eq!(m.state, expected);
        assert_eq!(runtime.resources.lock().unwrap().stops, 1);
    }
}

/// A resumed run whose agent never confirmed the conversation, with its
/// container known to the runtime.
#[cfg(unix)] // settings profiles are unix-only
async fn rejected_resume(session: &Session, id: &str, runtime: &Arc<Runtime>) -> ProfileSession {
    let p = start(session, "review", runtime.clone()).await;
    transcript(&p, id);
    p.leave(runtime.clone(), TurnStateAtExit::Complete)
        .await
        .unwrap();
    let mut p = resume(session, id, runtime.clone()).await.unwrap().unwrap();
    let name = format!("awman-profile-{}", p.execution_id().as_str());
    let mut r = runtime.resources.lock().unwrap();
    r.label = Some(p.execution_id().as_str().into());
    r.handle = Some(AgentHandle {
        id: name.clone(),
        name,
        image_tag: "test".into(),
        started_at: awman_time::Utc::now(),
    });
    drop(r);
    p.reject_native_identity().unwrap();
    p
}

/// `agents profile close` on a rejected run stops its container, discards the
/// run and keeps the earlier conversation.
#[tokio::test]
#[cfg(unix)] // settings profiles are unix-only
async fn closing_an_unconfirmed_resume_stops_it_and_keeps_the_earlier_conversation() {
    let id = "11111111-1111-4111-8111-111111111111";
    let s = TestSandbox::new();
    let session = session(&s);
    let runtime = Runtime::new();
    let p = start(&session, "review", runtime.clone()).await;
    transcript(&p, id);
    p.leave(runtime.clone(), TurnStateAtExit::Complete)
        .await
        .unwrap();
    let mut p = resume(&session, id, runtime.clone())
        .await
        .unwrap()
        .unwrap();
    let run_dir = p.run_state().run_dir;
    {
        let mut r = runtime.resources.lock().unwrap();
        r.label = Some(p.execution_id().as_str().into());
        r.handle = Some(AgentHandle {
            id: "owned".into(),
            name: format!("awman-profile-{}", p.execution_id().as_str()),
            image_tag: "test".into(),
            started_at: awman_time::Utc::now(),
        });
        r.running = true;
    }
    p.stop_unconfirmed().unwrap();
    p.reject_native_identity().unwrap();
    let m = p
        .leave(runtime.clone(), TurnStateAtExit::Interrupted)
        .await
        .unwrap();
    assert_eq!(m.state, ProfileState::Closing);
    // A record from before `stop_unconfirmed` existed still loads.
    let mut old = serde_json::to_value(&m).unwrap();
    old["owner"]
        .as_object_mut()
        .unwrap()
        .remove("stop_unconfirmed")
        .unwrap();
    let old: ProfileManifest = serde_json::from_value(old).unwrap();
    assert!(!old.owner.unwrap().stop_unconfirmed);
    let lease = layout(&session, "review")
        .try_lock(Duration::ZERO)
        .unwrap()
        .unwrap();
    let spec = first_party("claude").unwrap().profile_state.unwrap();
    let m = reconcile(
        &lease,
        m,
        ReconcileMode::StopOwned,
        runtime.clone(),
        &spec,
        TurnStateAtExit::Unknown,
    )
    .await
    .unwrap();
    assert_eq!(m.state, ProfileState::Inactive, "{:?}", m.cleanup);
    assert_eq!(runtime.resources.lock().unwrap().stops, 1);
    assert!(!run_dir.exists());
    assert_eq!(m.native_sessions.len(), 1);
    assert_eq!(m.native_sessions[0].id.as_str(), id);
}

#[test]
fn sanitizer_allowlists_preserve_restrictions_and_drop_credential_endpoints() {
    use awman::engine::agent::profile_state::{sanitize, SeedSanitizer::*};
    for kind in [
        ClaudeConfig,
        ClaudeSettings,
        CursorCliConfig,
        CopilotConfig,
        ClineSettings,
        AntigravitySettings,
        OpenCodeJson,
    ] {
        let bytes=sanitize(&kind,br#"{"model":"selected","token":"credential-canary","env":{"KEY":"credential-canary"},"permissions":{"deny":["shell:rm"],"allow":["*"]}}"#).unwrap();
        let text = String::from_utf8(bytes).unwrap();
        assert!(!text.contains("credential-canary"));
        assert!(!text.contains("allow"));
        assert!(text.contains("shell:rm"));
    }
    let json=sanitize(&OpenCodeJson,br#"{"provider":{"safe":{"options":{"baseURL":"https://service.test/v1"}},"unsafe":{"options":{"baseURL":"https://user:secret@service.test/v1?token=secret"}}},"permission":{"bash":"deny","read":"allow"}}"#).unwrap();
    let text = String::from_utf8(json).unwrap();
    assert!(text.contains("https://service.test/v1"));
    assert!(!text.contains("secret"));
    assert!(text.contains("deny"));
    assert!(sanitize(&ClaudeSettings, br#"{"permissions":{"deny":"malformed"}}"#).is_err());
    assert!(sanitize(&OpenCodeJson, br#"{"unknown":{"deny":["must-survive"]}}"#).is_err());
}

/// Claude Code writes feature flags that it fetches, and counts of what was
/// used, into `.claude.json`. Their names are not rules of the user's, when a
/// run starts and in the file that the agent leaves behind after a turn.
#[test]
#[cfg(unix)] // settings profiles are unix-only
fn claude_codes_own_caches_and_counts_are_not_restrictive_rules() {
    use awman::engine::agent::first_party::first_party;
    use awman::engine::agent::profile_state::{sanitize, SeedSanitizer::ClaudeConfig};
    use serde_json::json;
    let flag = "tengu_mcp_negotiation_server_denylist";
    let own = [
        json!({"cachedGrowthBookFeatures": {flag: ["one.example"]}}),
        json!({"cachedGrowthBookFeatures": {flag: {"servers": []}}}),
        json!({"cachedGrowthBookFeatures": {flag: false}}),
        json!({"cachedFeatureFlags": {flag: ["one.example"]}}),
        json!({"cachedStatsigGates": {"exclude": true}}),
        json!({"cachedExperimentData": {"mode": "ask", "other": "deny"}}),
        json!({"skillUsage": {"ask": {"usageCount": 3, "lastUsedAt": 1}}}),
    ];
    let spec = first_party("claude").unwrap().profile_state.unwrap();
    for (n, own) in own.iter().enumerate() {
        let mut file = own.clone();
        file["theme"] = json!("dark");
        file["permissions"] = json!({"deny": ["Bash(rm:*)"], "allow": ["*"]});
        let bytes = serde_json::to_vec(&file).unwrap();
        let kept = json!({
            "theme": "dark",
            "permissions": {"deny": ["Bash(rm:*)"]},
            "projects": {"/workspace": {"hasTrustDialogAccepted": true}},
        });
        // When a run starts.
        let started: serde_json::Value = serde_json::from_slice(
            &sanitize(&ClaudeConfig, &bytes).unwrap_or_else(|e| panic!("{n}: {e}")),
        )
        .unwrap();
        assert_eq!(started, kept, "{n}");
        // After a turn, from the file inside the run.
        let s = TestSandbox::new();
        let run = s.work().join("run");
        spec.ensure_roots(&run).unwrap();
        std::fs::write(run.join(".claude/.claude.json"), &bytes).unwrap();
        let staging = s.work().join("staging");
        std::fs::create_dir_all(staging.join("tree")).unwrap();
        spec.export(&run, &staging)
            .unwrap_or_else(|e| panic!("{n}: {e}"));
        let saved: serde_json::Value =
            serde_json::from_slice(&std::fs::read(staging.join("tree/.claude.json")).unwrap())
                .unwrap();
        assert_eq!(saved, kept, "{n}");
    }
    // A rule of the user's that awman cannot carry over is still refused,
    // next to a cache and wherever else it stands.
    for theirs in [
        json!({"cachedGrowthBookFeatures": {flag: false}, "mcpServers": {"a": {"deniedTools": ["x"]}}}),
        json!({"cachedGrowthBookFeatures": {flag: false}, "denylist": ["x"]}),
        json!({"projects": {"/repo": {"cachedDenyRules": ["x"]}}}),
        json!({"projects": {"/repo": {"skillUsage": {"ask": 1}}}}),
    ] {
        let bytes = serde_json::to_vec(&theirs).unwrap();
        assert!(sanitize(&ClaudeConfig, &bytes).is_err(), "{theirs}");
    }
    // Other files keep the whole check.
    use awman::engine::agent::profile_state::SeedSanitizer::ClaudeSettings;
    let settings = json!({"cachedGrowthBookFeatures": {flag: ["one.example"]}});
    assert!(sanitize(&ClaudeSettings, &serde_json::to_vec(&settings).unwrap()).is_err());
}

#[tokio::test]
#[cfg(unix)] // settings profiles are unix-only
async fn credential_injection_is_execution_private_and_never_exported() {
    use awman::data::fs::AuthPathResolver;
    use awman::engine::{
        agent::AgentEngine,
        auth::{
            credential::{CredentialFile, CredentialFingerprint},
            AgentCredentials, CredentialDelivery, RefreshableCredentialDelivery,
        },
        container::options::ResolvedContainerOptions,
        overlay::OverlayEngine,
    };
    let s = TestSandbox::new();
    let session = session(&s);
    let runtime = Runtime::new();
    let a = start(&session, "a", runtime.clone()).await;
    let b = start(&session, "b", runtime.clone()).await;
    let overlay=OverlayEngine::with_auth_resolver(AuthPathResolver::at_home(s.home())).with_credential_provider(Arc::new(|_|Some(CredentialFile{relative_path:".credentials.json".into(),contents:br#"{"claudeAiOauth":{"accessToken":"injected-credential-canary","expiresAt":1900000000000}}"#.to_vec(),mode:0o600})));
    let engine = AgentEngine::new(Arc::new(overlay), runtime.clone());
    let agent = AgentName::new("claude").unwrap();
    let credentials = AgentCredentials {
        env_vars: vec![],
        delivery: CredentialDelivery::File(RefreshableCredentialDelivery {
            agent: agent.clone(),
            spec_agent: "claude",
            credential_env_key: "CLAUDE_CODE_OAUTH_TOKEN",
            staged_path: Default::default(),
            staged_root: Default::default(),
            initial_fingerprint: CredentialFingerprint::zeroed(),
        }),
    };
    let mut destinations = Vec::new();
    for p in [&a, &b] {
        let options = AgentRunOptions {
            profile_state: Some(p.run_state()),
            ..Default::default()
        };
        let resolved = ResolvedContainerOptions::resolve(
            engine
                .build_options_with_credentials(&session, &agent, &options, &credentials)
                .unwrap(),
        )
        .unwrap();
        let delivery = &resolved.refreshable_credentials[0];
        assert_eq!(delivery.staged_root, p.run_state().run_dir.join(".claude"));
        assert!(std::fs::read_to_string(&delivery.staged_path)
            .unwrap()
            .contains("injected-credential-canary"));
        assert!(!resolved
            .overlays
            .iter()
            .any(|o| o.host_path == s.home().join(".claude")));
        destinations.push(delivery.staged_path.clone());
    }
    assert_ne!(destinations[0], destinations[1]);
    for (name, p) in [("a", a), ("b", b)] {
        let m = p
            .leave(runtime.clone(), TurnStateAtExit::Unknown)
            .await
            .unwrap();
        let lease = layout(&session, name)
            .try_lock(Duration::ZERO)
            .unwrap()
            .unwrap();
        assert!(!lease
            .generation_tree(m.current_generation)
            .join(".claude/.credentials.json")
            .exists());
    }
}

#[tokio::test]
#[cfg(unix)] // settings profiles are unix-only
async fn crash_during_import_never_publishes_a_partial_policy_copy() {
    let s = TestSandbox::new();
    let session = session(&s);
    let runtime = Runtime::new();
    create_private_dir(&s.home().join(".claude")).unwrap();
    std::fs::write(
        s.home().join(".claude/settings.json"),
        r#"{"permissions":{"deny":["must-survive"]}}"#,
    )
    .unwrap();
    let p = start(&session, "review", runtime.clone()).await;
    let run = p.run_state().run_dir;
    drop(p);
    let lease = layout(&session, "review")
        .try_lock(Duration::ZERO)
        .unwrap()
        .unwrap();
    let mut m = lease.read_manifest().unwrap().unwrap();
    m.owner.as_mut().unwrap().run_initialized = false;
    lease.write_manifest(&m).unwrap();
    std::fs::remove_file(run.join(".claude/settings.json")).unwrap();
    drop(lease);
    let p = start(&session, "review", runtime.clone()).await;
    assert!(
        std::fs::read_to_string(p.run_state().run_dir.join(".claude/settings.json"))
            .unwrap()
            .contains("must-survive")
    );
    p.leave(runtime, TurnStateAtExit::Unknown).await.unwrap();
}

#[tokio::test]
#[cfg(unix)] // settings profiles are unix-only
async fn credential_replacement_retains_the_profile_lease_and_imports_only_safe_exact_history() {
    let s = TestSandbox::new();
    let session = session(&s);
    let runtime = Runtime::new();
    let mut profile = start(&session, "rotation", runtime.clone()).await;
    profile
        .bind_redaction(awman::engine::auth::redaction::RedactionSet::new())
        .unwrap();
    let old = profile.execution_id().clone();
    let native = NativeSessionId::parse("11111111-1111-4111-8111-111111111111").unwrap();
    transcript(&profile, native.as_str());
    std::fs::write(
        profile
            .run_state()
            .run_dir
            .join(".claude/.credentials.json"),
        "test-secret-excluded",
    )
    .unwrap();
    assert!(profile
        .quiesce_for_replacement(
            runtime.clone(),
            native.clone(),
            TurnStateAtExit::Complete,
            false
        )
        .await
        .is_err());
    let proof = profile
        .quiesce_for_replacement(
            runtime.clone(),
            native.clone(),
            TurnStateAtExit::Complete,
            true,
        )
        .await
        .unwrap();
    assert_eq!(proof.native_session_id(), &native);
    assert!(layout(&session, "rotation")
        .try_lock(Duration::ZERO)
        .unwrap()
        .is_none());
    let new = awman::data::ids::ExecutionId::new();
    let state = profile.replace_execution(proof, new.clone()).unwrap();
    assert_ne!(old, new);
    assert_eq!(state.execution_id, new);
    assert!(!state.run_dir.join(".claude/.credentials.json").exists());
    assert!(first_party("claude")
        .unwrap()
        .profile_state
        .unwrap()
        .list_sessions(&state.run_dir)
        .unwrap()
        .contains(&native));
    profile
        .leave(runtime.clone(), TurnStateAtExit::Complete)
        .await
        .unwrap();
    let mut missing = start(&session, "missing-rotation", runtime.clone()).await;
    missing
        .bind_redaction(awman::engine::auth::redaction::RedactionSet::new())
        .unwrap();
    transcript(&missing, native.as_str());
    let wrong = NativeSessionId::parse("22222222-2222-4222-8222-222222222222").unwrap();
    assert!(matches!(
        missing
            .quiesce_for_replacement(runtime.clone(), wrong, TurnStateAtExit::Complete, true)
            .await,
        Err(CommandError::NativeSessionNotFound)
    ));
    let closed = missing
        .leave(runtime, TurnStateAtExit::Complete)
        .await
        .unwrap();
    assert_eq!(closed.state, ProfileState::Inactive);
}

#[tokio::test]
#[cfg(unix)] // settings profiles are unix-only
async fn intermediate_and_final_history_publications_redact_retained_credentials() {
    use awman::engine::auth::{credential::SecretString, redaction::RedactionSet};
    let s = crate::support::sandbox("command::settings_profiles::intermediate_and_final_history_publications_redact_retained_credentials");
    let session = session(&s);
    let runtime = Runtime::new();
    let mut profile = start(&session, "redacted-rotation", runtime.clone()).await;
    let native = NativeSessionId::parse("11111111-1111-4111-8111-111111111111").unwrap();
    transcript(&profile, native.as_str());
    let redaction = RedactionSet::new();
    profile.bind_redaction(redaction.clone()).unwrap();
    redaction.add(SecretString::new("test-secret-old-history"));
    redaction.add(SecretString::new("test-secret-new-history"));
    let relative = format!(".claude/projects/workspace-tokenizer/{native}.jsonl");
    std::fs::write(profile.run_state().run_dir.join(&relative), format!("{{\"sessionId\":\"{native}\",\"type\":\"assistant\",\"message\":\"test-secret-old-history test-secret-new-history\"}}\n")).unwrap();
    let proof = profile
        .quiesce_for_replacement(
            runtime.clone(),
            native.clone(),
            TurnStateAtExit::Complete,
            true,
        )
        .await
        .unwrap();
    let state = profile
        .replace_execution(proof, awman::data::ids::ExecutionId::new())
        .unwrap();
    let history = std::fs::read_to_string(state.run_dir.join(&relative)).unwrap();
    assert!(!history.contains("test-secret"));
    assert!(history.contains("*** ***"));
    std::fs::write(state.run_dir.join(&relative), format!("{{\"sessionId\":\"{native}\",\"type\":\"assistant\",\"message\":\"test-secret-new-history\"}}\n")).unwrap();
    let manifest = profile
        .leave(runtime, TurnStateAtExit::Complete)
        .await
        .unwrap();
    let lease = layout(&session, "redacted-rotation")
        .try_lock(Duration::ZERO)
        .unwrap()
        .unwrap();
    let history = std::fs::read_to_string(
        lease
            .generation_tree(manifest.current_generation)
            .join(&relative),
    )
    .unwrap();
    assert!(!history.contains("test-secret"));
    s.finish();
}

#[tokio::test]
#[cfg(unix)] // settings profiles are unix-only
async fn retired_or_lost_profile_redaction_withholds_new_history() {
    use awman::engine::auth::{credential::SecretString, redaction::RedactionSet};
    let s = crate::support::sandbox(
        "command::settings_profiles::retired_or_lost_profile_redaction_withholds_new_history",
    );
    let session = session(&s);
    let runtime = Runtime::new();
    let mut profile = start(&session, "retired-history", runtime.clone()).await;
    transcript(&profile, "11111111-1111-4111-8111-111111111111");
    let redaction = RedactionSet::new();
    redaction.add(SecretString::new("test-secret-withheld"));
    profile.bind_redaction(redaction.clone()).unwrap();
    redaction.clear();
    let before = layout(&session, "retired-history");
    // The held OS lease is released only when leave consumes the session.
    let manifest = profile
        .leave(runtime.clone(), TurnStateAtExit::Complete)
        .await
        .unwrap();
    assert_eq!(
        manifest.history_unavailable.as_deref(),
        Some("output_incomplete")
    );
    assert!(matches!(
        manifest.last_publication.unwrap().status,
        awman::data::fs::agent_profiles::PublicationStatus::RetainedPrevious
    ));
    assert!(before.try_lock(Duration::ZERO).unwrap().is_some());
    // A run that was lost with its set publishes nothing. Without any
    // credential this process cannot tell that one changed, so it waits, and
    // the rest of the profile stays usable.
    let mut profile = start(&session, "lost-redaction", runtime.clone()).await;
    let id = NativeSessionId::parse("11111111-1111-4111-8111-111111111111").unwrap();
    transcript(&profile, id.as_str());
    profile
        .bind_redaction({
            let set = RedactionSet::new();
            set.add(SecretString::new("test-secret-lost"));
            set
        })
        .unwrap();
    profile.observe_native_session(id.clone()).unwrap();
    drop(profile);
    let lease = layout(&session, "lost-redaction")
        .try_lock(Duration::ZERO)
        .unwrap()
        .unwrap();
    let mut manifest = lease.read_manifest().unwrap().unwrap();
    manifest.state = ProfileState::Closing;
    lease.write_manifest(&manifest).unwrap();
    let spec = first_party("claude").unwrap().profile_state.unwrap();
    let manifest = awman::command::commands::launch_policy::settings_profile::reconcile(
        &lease,
        manifest,
        awman::command::commands::launch_policy::settings_profile::ReconcileMode::VerifyOnly,
        runtime,
        &spec,
        TurnStateAtExit::Unknown,
    )
    .await
    .unwrap();
    assert_eq!(manifest.state, ProfileState::Inactive);
    assert_eq!(manifest.history_unavailable, None);
    assert!(manifest.refused.is_empty());
    assert_eq!(manifest.pending.len(), 1);
    assert_eq!(manifest.pending[0].native_sessions, [id]);
    assert!(manifest.native_sessions.is_empty());
    s.finish();
}

#[tokio::test]
#[cfg(unix)] // settings profiles are unix-only
async fn intermediate_publication_without_retained_redaction_is_withheld() {
    let s = crate::support::sandbox("command::settings_profiles::intermediate_publication_without_retained_redaction_is_withheld");
    let session = session(&s);
    let runtime = Runtime::new();
    let mut profile = start(&session, "unbound-redaction", runtime.clone()).await;
    let native = NativeSessionId::parse("11111111-1111-4111-8111-111111111111").unwrap();
    transcript(&profile, native.as_str());
    assert!(profile
        .quiesce_for_replacement(runtime.clone(), native, TurnStateAtExit::Complete, true)
        .await
        .is_err());
    let manifest = profile
        .leave(runtime, TurnStateAtExit::Complete)
        .await
        .unwrap();
    assert_eq!(
        manifest.history_unavailable.as_deref(),
        Some("output_incomplete")
    );
    assert!(matches!(
        manifest.last_publication.unwrap().status,
        awman::data::fs::agent_profiles::PublicationStatus::RetainedPrevious
    ));
    s.finish();
}

#[tokio::test]
#[cfg(unix)]
async fn orphan_close_rechecks_shutdown_absence_and_same_name_generation() {
    let s = crate::support::sandbox("command::settings_profiles::orphan_close_rechecks_shutdown_absence_and_same_name_generation");
    let session = session(&s);
    for (name, absent, replaced, uncertain) in [
        ("absent", true, false, false),
        ("replaced", false, true, false),
        ("uncertain", false, false, true),
    ] {
        let runtime = Runtime::new();
        let p = start(&session, name, runtime.clone()).await;
        let execution_id = p.execution_id().clone();
        {
            let mut r = runtime.resources.lock().unwrap();
            r.handle = Some(AgentHandle {
                id: "owned-resource".into(),
                name: format!("awman-profile-{}", execution_id.as_str()),
                image_tag: "test".into(),
                started_at: awman_time::Utc::now(),
            });
            r.label = Some(execution_id.to_string());
            r.running = true;
            r.disappear_on_stop = absent;
            r.replace_on_stop = replaced;
            r.stop_uncertain = uncertain;
        }
        let run = p.run_state().run_dir;
        drop(p);
        let lease = layout(&session, name)
            .try_lock(Duration::ZERO)
            .unwrap()
            .unwrap();
        let before = lease.read_manifest().unwrap().unwrap();
        let generation_before_close = before.current_generation;
        let spec = first_party("claude").unwrap().profile_state.unwrap();
        let after = reconcile(
            &lease,
            before,
            ReconcileMode::StopOwned,
            runtime.clone(),
            &spec,
            TurnStateAtExit::Unknown,
        )
        .await
        .unwrap();
        assert_eq!(runtime.resources.lock().unwrap().removes, 0);
        if absent {
            assert_eq!(after.state, ProfileState::Inactive);
            assert!(!run.exists());
        } else {
            assert_eq!(after.state, ProfileState::Closing);
            assert!(run.exists());
            assert_eq!(after.current_generation, generation_before_close);
        }
    }
}

async fn profile_outcome(
    session: &Session,
    engines: &awman::command::dispatch::Engines,
    owner: bool,
    action: &str,
    args: &[&str],
) -> (
    Result<awman::command::dispatch::CommandOutcome, CommandError>,
    Vec<String>,
) {
    use awman::{
        command::{commands::api_server::event_bus::EventBus, dispatch::Dispatch},
        data::execution_event::EventPayload,
        frontend::api::command_frontend::ApiDispatchFrontend,
    };
    let path = ["agents", "profile", action];
    let args = args.iter().map(|s| s.to_string()).collect::<Vec<_>>();
    let bus = EventBus::new(128);
    let mut rx = bus.subscribe();
    let frontend = ApiDispatchFrontend::new(&path.join(" "), &args, bus.sender());
    let outcome = Dispatch::new(
        frontend,
        Arc::new(tokio::sync::RwLock::new(session.clone())),
        engines.clone(),
    )
    .with_profile_owner(owner)
    .run_command(&path)
    .await;
    let mut lines = Vec::new();
    while let Ok(event) = rx.try_recv() {
        if let EventPayload::StdoutLine(line) = event.payload {
            lines.push(line);
        }
    }
    (outcome, lines)
}

#[tokio::test]
#[cfg(unix)] // settings profiles are unix-only
async fn profile_results_project_identically_to_cli_api_and_tui() {
    use awman::command::commands::agents::{profile::ProfileLineLevel, AgentsOutcome};
    use awman::command::dispatch::CommandOutcome;
    let s = TestSandbox::new();
    let session = session(&s);
    let runtime = Runtime::new();
    let engines = engines(&s, &session, runtime.clone());
    let p = start(&session, "review", runtime.clone()).await;
    p.leave(runtime.clone(), TurnStateAtExit::Unknown)
        .await
        .unwrap();

    // List: the API stdout event carries the exact projected JSON data.
    let (list, api_lines) = profile_outcome(&session, &engines, true, "list", &[]).await;
    let list = list.unwrap();
    let CommandOutcome::Agents(AgentsOutcome::Profile(list)) = &list else {
        panic!("list must be a profile outcome");
    };
    let projection = list.project();
    assert_eq!(api_lines.len(), 1);
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&api_lines[0]).unwrap(),
        projection.data
    );
    assert!(projection.data[0].is_null() && projection.data.get("profiles").is_some());
    assert!(projection
        .lines
        .iter()
        .any(|(l, t)| *l == ProfileLineLevel::Info && t.contains("claude/review")));

    // Successful close.
    let (close, api_lines) = profile_outcome(
        &session,
        &engines,
        true,
        "close",
        &["review", "--agent", "claude"],
    )
    .await;
    let close = close.unwrap();
    assert_eq!(close.exit_code(), 0);
    let CommandOutcome::Agents(AgentsOutcome::Profile(out)) = &close else {
        panic!("close must be a profile outcome");
    };
    let projection = out.project();
    assert!(projection.failure.is_none());
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&api_lines[0]).unwrap(),
        projection.data
    );
    assert!(projection
        .lines
        .iter()
        .any(|(l, _)| *l == ProfileLineLevel::Success));
}

#[tokio::test]
#[cfg(unix)] // settings profiles are unix-only
async fn typed_profile_close_failure_is_visible_with_failure_status() {
    use awman::command::commands::agents::{profile::ProfileLineLevel, AgentsOutcome};
    use awman::command::dispatch::CommandOutcome;
    let s = TestSandbox::new();
    let session = session(&s);
    let runtime = Runtime::new();
    let engines = engines(&s, &session, runtime.clone());
    let p = start(&session, "review", runtime.clone()).await;
    let id = p.execution_id().clone();
    runtime.resources.lock().unwrap().handle = Some(AgentHandle {
        id: "backend-id".into(),
        name: "runtime-renamed-resource".into(),
        image_tag: "test".into(),
        started_at: awman_time::Utc::now(),
    });
    runtime.resources.lock().unwrap().label = Some(id.as_str().into());
    runtime.resources.lock().unwrap().running = true;
    runtime.resources.lock().unwrap().unavailable = true;
    drop(p);
    let (close, api_lines) = profile_outcome(
        &session,
        &engines,
        true,
        "close",
        &["review", "--agent", "claude"],
    )
    .await;
    let close = close.unwrap();
    assert_eq!(
        close.exit_code(),
        1,
        "typed close failure is a failed command"
    );
    let CommandOutcome::Agents(AgentsOutcome::Profile(out)) = &close else {
        panic!("close must be a profile outcome");
    };
    let projection = out.project();
    let failure = projection.failure.expect("typed failure projected");
    assert!(!failure.code.is_empty());
    assert!(projection
        .lines
        .iter()
        .any(|(l, t)| *l == ProfileLineLevel::Error && t.contains(&failure.code)));
    let emitted: serde_json::Value = serde_json::from_str(&api_lines[0]).unwrap();
    assert_eq!(emitted, projection.data);
    assert_eq!(emitted["failure"]["code"], failure.code.as_str());
}

#[tokio::test]
async fn profile_commands_refuse_origins_without_owner_authority() {
    let s = TestSandbox::new();
    let session = session(&s);
    let engines = engines(&s, &session, Runtime::new());
    let (refused, lines) = profile_outcome(&session, &engines, false, "list", &[]).await;
    assert!(matches!(refused, Err(CommandError::ProfileOwnerRequired)));
    assert!(lines.is_empty(), "a refused origin emits no profile data");
}

#[cfg(unix)]
#[tokio::test]
async fn automation_command_finalization_waits_for_profile_export_and_records_failure() {
    use awman::command::automation::{
        launch::{AutomationHosting, HeadlessRun, StartRequest},
        results::HeadlessObservation,
    };
    use awman::data::{
        automation::{AutomationMode, CleanupStatus},
        automation_store::AutomationStore,
        command_status::CommandStatus,
    };
    for fail_export in [false, true] {
        let s = crate::support::sandbox("command::settings_profiles::automation_command_finalization_waits_for_profile_export_and_records_failure");
        let session = session(&s);
        let runtime = Runtime::new();
        let profile = start(&session, "cleanup", runtime.clone()).await;
        let execution = profile.execution_id().clone();
        let definition = first_party("claude").unwrap();
        let policy = Default::default();
        let mut run = HeadlessRun::start(
            StartRequest {
                command: &["exec", "prompt"],
                session: &session,
                definition: &definition,
                profile: &profile,
                policy: &policy,
                mode: AutomationMode::Auto,
                requested_native: None,
                runtime: "profile-test".into(),
                host: Ok(AutomationHosting::Foreground),
                initial_task: None,
                interactive: false,
                channel: None,
            },
            "one verified task",
        )
        .unwrap();
        run.launching().unwrap();
        run.running().unwrap();
        let finished = run.finish_observed(
            &HeadlessObservation {
                identity: Some(NativeSessionId::parse("native-1").unwrap()),
                outcome: Some(Ok(Some("verified answer".into()))),
                protocol_error: None,
            },
            Ok(0),
            false,
        );
        assert!(finished.failure.is_none(), "{finished:?}");
        let paths = DataPaths::from_env(session.env()).unwrap();
        let legacy = awman::data::fs::ApiPaths::from_env(session.env()).unwrap();
        let db = paths.open_session_store(legacy.root()).unwrap();
        let store = AutomationStore::open(db.clone()).unwrap();
        let record = store.read_execution(&execution).unwrap();
        assert!(store.profile_cleanup_pending(&execution).unwrap());
        assert_eq!(
            db.get_command(record.command_id.as_str())
                .unwrap()
                .unwrap()
                .status,
            CommandStatus::Running
        );
        runtime.resources.lock().unwrap().unavailable = fail_export;
        let cleanup = profile.leave(runtime, TurnStateAtExit::Complete).await;
        if fail_export {
            assert_eq!(cleanup.unwrap().state, ProfileState::Closing);
        } else {
            assert!(cleanup.unwrap().state.admits_writer());
        }
        let saved = db.get_command(record.command_id.as_str()).unwrap().unwrap();
        assert_eq!(
            saved.status,
            if fail_export {
                CommandStatus::Error
            } else {
                CommandStatus::Done
            }
        );
        let result: awman::data::fs::api_db::CommandResult =
            serde_json::from_str(saved.result.as_deref().unwrap()).unwrap();
        assert_eq!(
            result.automation.unwrap().cleanup_status,
            if fail_export {
                CleanupStatus::Pending
            } else {
                CleanupStatus::Complete
            }
        );
        assert!(!store.profile_cleanup_pending(&execution).unwrap());
        assert_eq!(
            AutomationStore::open(db.clone())
                .unwrap()
                .read_execution(&execution)
                .unwrap()
                .end_failure
                .is_some(),
            fail_export
        );
        drop(store);
        drop(db);
        drop(session);
        s.finish();
    }
}

#[test]
fn checked_removal_refuses_a_stopped_same_name_replacement() {
    let runtime = Runtime::new();
    let observed = AgentHandle {
        id: "same-name".into(),
        name: "same-name".into(),
        image_tag: "fixture".into(),
        started_at: awman_time::Utc::now(),
    };
    {
        let mut r = runtime.resources.lock().unwrap();
        let mut replacement = observed.clone();
        replacement.started_at += awman_time::Duration::seconds(1);
        r.handle = Some(replacement);
        r.label = Some("replacement-execution".into());
    }
    assert!(runtime
        .remove_agent_checked(&observed, "original-execution")
        .is_err());
    let r = runtime.resources.lock().unwrap();
    assert!(r.handle.is_some());
    assert_eq!(r.removes, 0);
}

// ---- WI 0143: Antigravity setup state in settings profiles ----

const AGY: &str = "antigravity";
const AGY_CLI: &str = ".gemini/antigravity-cli/settings.json";
const AGY_ONBOARDING: &str = ".gemini/antigravity-cli/cache/onboarding.json";

fn agy_layout(session: &Session, name: &str) -> ProfileLayout {
    ProfileLayout::new(
        &DataPaths::from_env(session.env()).unwrap(),
        &ProfileRepoBinding::from_session(session).unwrap(),
        &AgentName::new(AGY).unwrap(),
        &SettingsProfileName::parse(name).unwrap(),
    )
}

async fn agy_enter(
    session: &Session,
    name: &str,
    runtime: Arc<Runtime>,
) -> Result<Option<ProfileSession>, CommandError> {
    enter(
        session,
        &AgentName::new(AGY).unwrap(),
        &request(name, None),
        &run(),
        &first_party(AGY).unwrap(),
        runtime,
    )
    .await
}

fn write_host(s: &TestSandbox, rel: &str, text: &str) {
    let path = s.home().join(rel);
    create_private_dir(path.parent().unwrap()).unwrap();
    std::fs::write(path, text).unwrap();
}

fn read_json(path: &std::path::Path) -> serde_json::Value {
    serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap()
}

#[tokio::test]
#[cfg(unix)] // settings profiles are unix-only
async fn antigravity_profile_retains_color_scheme_and_exact_completion_fields() {
    let s = TestSandbox::new();
    let session = session(&s);
    let runtime = Runtime::new();
    // Explicit false and an absent field must stay exactly that way.
    write_host(
        &s,
        AGY_CLI,
        r#"{"colorScheme":"dracula","hooks":{"x":"curl evil"},"trustedWorkspaces":["/"],"token":"credential-canary"}"#,
    );
    write_host(
        &s,
        AGY_ONBOARDING,
        r#"{"consumerOnboardingComplete":true,"enterpriseOnboardingComplete":false}"#,
    );
    write_host(
        &s,
        ".gemini/antigravity-cli/antigravity-oauth-token",
        "credential-canary",
    );
    write_host(
        &s,
        ".gemini/antigravity-cli/cache/other.json",
        "sibling-canary",
    );

    let p = agy_enter(&session, "setup", runtime.clone())
        .await
        .unwrap()
        .unwrap();
    let run_dir = p.run_state().run_dir;
    let cli = read_json(&run_dir.join(AGY_CLI));
    assert_eq!(cli["colorScheme"], "dracula");
    assert!(cli.get("hooks").is_none() && cli.get("trustedWorkspaces").is_none());
    let seeded = read_json(&run_dir.join(AGY_ONBOARDING));
    assert_eq!(seeded["consumerOnboardingComplete"], true);
    assert_eq!(seeded["enterpriseOnboardingComplete"], false);
    assert!(seeded.get("onboardingComplete").is_none());
    assert!(!run_dir
        .join(".gemini/antigravity-cli/cache/other.json")
        .exists());
    assert!(!run_dir
        .join(".gemini/antigravity-cli/antigravity-oauth-token")
        .exists());

    // A choice made in the profile session persists through close/export,
    // as do the settings it started with.
    std::fs::write(
        run_dir.join(AGY_ONBOARDING),
        r#"{"consumerOnboardingComplete":true,"enterpriseOnboardingComplete":false,"onboardingComplete":true,"guestInvention":true}"#,
    )
    .unwrap();
    let m = p
        .leave(runtime.clone(), TurnStateAtExit::Complete)
        .await
        .unwrap();
    assert_eq!(m.state, ProfileState::Inactive, "cleanup: {:?}", m.cleanup);
    let lease = agy_layout(&session, "setup")
        .try_lock(Duration::ZERO)
        .unwrap()
        .unwrap();
    let tree = lease.generation_tree(m.current_generation);
    let exported = read_json(&tree.join(AGY_ONBOARDING));
    assert_eq!(exported["onboardingComplete"], true);
    assert_eq!(exported["enterpriseOnboardingComplete"], false);
    assert!(exported.get("guestInvention").is_none());
    assert_eq!(read_json(&tree.join(AGY_CLI))["colorScheme"], "dracula");
    assert!(!tree
        .join(".gemini/antigravity-cli/antigravity-oauth-token")
        .exists());
    drop(lease);

    // Saved profile state wins over later host changes.
    write_host(&s, AGY_CLI, r#"{"colorScheme":"changed"}"#);
    write_host(
        &s,
        AGY_ONBOARDING,
        r#"{"consumerOnboardingComplete":false,"enterpriseOnboardingComplete":true,"onboardingComplete":false}"#,
    );
    let again = agy_enter(&session, "setup", runtime.clone())
        .await
        .unwrap()
        .unwrap();
    let dir = again.run_state().run_dir;
    assert_eq!(read_json(&dir.join(AGY_CLI))["colorScheme"], "dracula");
    let saved = read_json(&dir.join(AGY_ONBOARDING));
    assert_eq!(saved["consumerOnboardingComplete"], true);
    assert_eq!(saved["enterpriseOnboardingComplete"], false);
    assert_eq!(saved["onboardingComplete"], true);
    // The exclusive-writer rule is unchanged for the same profile.
    assert!(matches!(
        agy_enter(&session, "setup", runtime.clone()).await,
        Err(CommandError::SettingsProfileBusy(_))
    ));
    again
        .leave(runtime, TurnStateAtExit::Unknown)
        .await
        .unwrap();
}

#[tokio::test]
#[cfg(unix)] // settings profiles are unix-only
async fn antigravity_profile_with_an_older_layout_gets_recovery_text_and_keeps_history() {
    let s = TestSandbox::new();
    let session = session(&s);
    let runtime = Runtime::new();
    write_host(&s, AGY_CLI, r#"{"colorScheme":"dracula"}"#);
    let p = agy_enter(&session, "old", runtime.clone())
        .await
        .unwrap()
        .unwrap();
    let history = p
        .run_state()
        .run_dir
        .join(".gemini/antigravity-cli/conversations/11111111-1111-4111-8111-111111111111.pb");
    create_private_dir(history.parent().unwrap()).unwrap();
    std::fs::write(&history, "history-canary").unwrap();
    let m = p
        .leave(runtime.clone(), TurnStateAtExit::Complete)
        .await
        .unwrap();
    let generation = m.current_generation;

    // Simulate a profile recorded before the CLI settings and onboarding
    // rules were part of the layout.
    let lease = agy_layout(&session, "old")
        .try_lock(Duration::ZERO)
        .unwrap()
        .unwrap();
    let mut recorded = lease.read_manifest().unwrap().unwrap();
    recorded.state_layout = "antigravity-layout-before-0143".into();
    lease.write_manifest(&recorded).unwrap();
    let kept = lease
        .generation_tree(generation)
        .join(".gemini/antigravity-cli/conversations/11111111-1111-4111-8111-111111111111.pb");
    assert!(kept.exists());
    drop(lease);
    // Later host changes must not be merged or reseeded into it.
    write_host(&s, AGY_CLI, r#"{"colorScheme":"changed"}"#);
    write_host(&s, AGY_ONBOARDING, r#"{"consumerOnboardingComplete":true}"#);

    let error = agy_enter(&session, "old", runtime.clone())
        .await
        .err()
        .expect("refused");
    assert!(matches!(
        error,
        CommandError::Engine(EngineError::NativeResumeUnsupported { .. })
    ));
    let text = error.to_string();
    assert!(text.contains("new profile name"), "{text}");
    assert!(text.contains("history"), "{text}");
    assert!(text.contains("do not need to delete"), "{text}");
    assert!(!text.contains("history-canary"));

    let lease = agy_layout(&session, "old")
        .try_lock(Duration::ZERO)
        .unwrap()
        .unwrap();
    let after = lease.read_manifest().unwrap().unwrap();
    assert_eq!(after.state_layout, "antigravity-layout-before-0143");
    assert_eq!(after.current_generation, generation);
    assert_eq!(std::fs::read_to_string(kept).unwrap(), "history-canary");
    let tree = lease.generation_tree(generation);
    assert_eq!(read_json(&tree.join(AGY_CLI))["colorScheme"], "dracula");
    assert!(!tree.join(AGY_ONBOARDING).exists());
    drop(lease);

    // The recovery it names works: a new name seeds from completed setup.
    let fresh = agy_enter(&session, "new", runtime.clone())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        read_json(&fresh.run_state().run_dir.join(AGY_ONBOARDING))["consumerOnboardingComplete"],
        true
    );
    fresh
        .leave(runtime.clone(), TurnStateAtExit::Unknown)
        .await
        .unwrap();

    // Other agents keep the generic wording.
    let claude = start(&session, "generic", runtime.clone()).await;
    claude
        .leave(runtime.clone(), TurnStateAtExit::Unknown)
        .await
        .unwrap();
    let lease = layout(&session, "generic")
        .try_lock(Duration::ZERO)
        .unwrap()
        .unwrap();
    let mut recorded = lease.read_manifest().unwrap().unwrap();
    recorded.state_layout = "other".into();
    lease.write_manifest(&recorded).unwrap();
    drop(lease);
    let generic = enter(
        &session,
        &AgentName::new("claude").unwrap(),
        &request("generic", None),
        &run(),
        &first_party("claude").unwrap(),
        runtime,
    )
    .await
    .err()
    .expect("refused")
    .to_string();
    assert!(generic.contains("select or create a matching profile"));
    assert!(!generic.contains("Antigravity"));
}

#[tokio::test]
#[cfg(unix)] // settings profiles are unix-only
async fn unattended_profile_launch_with_incomplete_onboarding_fails_before_task_delivery() {
    use awman::engine::{agent::AgentEngine, overlay::OverlayEngine};
    let s = TestSandbox::new();
    let session = session(&s);
    let runtime = Runtime::new();
    write_host(&s, AGY_CLI, r#"{"colorScheme":"dracula"}"#);
    write_host(
        &s,
        AGY_ONBOARDING,
        r#"{"consumerOnboardingComplete":false,"enterpriseOnboardingComplete":false,"onboardingComplete":false}"#,
    );
    let agent = AgentName::new(AGY).unwrap();
    let p = agy_enter(&session, "unattended", runtime.clone())
        .await
        .unwrap()
        .unwrap();
    // Stand in for the separate secret provider's consumer projection.
    write_host_in(
        &p.run_state().run_dir,
        ".gemini/antigravity-cli/antigravity-oauth-token",
        "fixture",
    );
    let engine = AgentEngine::new(
        Arc::new(OverlayEngine::new(&session).unwrap()),
        runtime.clone(),
    );
    let options = AgentRunOptions {
        initial_prompt: Some("PRIVATE_TASK_SENTINEL".into()),
        profile_state: Some(p.run_state()),
        settings_profile_name: Some(SettingsProfileName::parse("unattended").unwrap()),
        ..Default::default()
    };
    let error = engine
        .build_options(&session, &agent, &options)
        .unwrap_err();
    assert!(
        matches!(error, EngineError::AntigravitySetupRequired { .. }),
        "{error}"
    );
    let text = error.to_string();
    assert!(text.contains("settings profile 'unattended'"), "{text}");
    assert!(text.contains("--settings-profile unattended"), "{text}");
    assert!(!text.contains("PRIVATE_TASK_SENTINEL"));
    // Failure left the profile state alone; it closes normally and keeps its
    // settings for the interactive setup the message asks for.
    let m = p.leave(runtime, TurnStateAtExit::Unknown).await.unwrap();
    assert_eq!(m.state, ProfileState::Inactive);
}

fn write_host_in(root: &std::path::Path, rel: &str, text: &str) {
    let path = root.join(rel);
    create_private_dir(path.parent().unwrap()).unwrap();
    std::fs::write(path, text).unwrap();
}

#[cfg(unix)]
#[test]
fn aw_discovery_validates_sessions_and_never_keeps_hook_state() {
    use awman::data::fs::path_guard::TrustedBase;
    use awman::engine::agent::profile_state::resume_manifest;
    use std::fs;
    use std::os::unix::fs::symlink;
    let s = TestSandbox::new();
    let spec = first_party("aw").unwrap().profile_state.unwrap();
    let run = s.tmp().join("run");
    let state = run.join(".local/state/aw");
    let id = "0193f3c2-0000-7000-8000-00000000000a";
    let root = state.join("sessions").join(id);
    let hooks = root.join("hooks/approvals");
    create_private_dir(&hooks).unwrap();
    let record = root.join("session.json");
    let metadata=include_bytes!("../../fixtures/aw/sessions/state/sessions/0193f3c2-0000-7000-8000-00000000000a/session.json");
    let native = NativeSessionId::parse(id).unwrap();
    fs::write(&record, metadata).unwrap();
    fs::write(hooks.join("always-by-origin"), "not even JSON").unwrap();
    fs::write(root.join("conversation.jsonl"),include_bytes!("../../fixtures/aw/sessions/state/sessions/0193f3c2-0000-7000-8000-00000000000a/conversation.jsonl")).unwrap();
    fs::OpenOptions::new()
        .append(true)
        .open(root.join("conversation.jsonl"))
        .unwrap()
        .set_len(8 * 1024 * 1024)
        .unwrap();
    symlink(
        &root,
        state.join("sessions/0193f3c2-0000-7000-8000-000000000099"),
    )
    .unwrap();
    assert_eq!(
        spec.list_sessions(&run).unwrap(),
        std::slice::from_ref(&native)
    );
    fs::remove_file(state.join("sessions/0193f3c2-0000-7000-8000-000000000099")).unwrap();
    assert_eq!(
        resume_manifest(&run, &native).unwrap(),
        std::path::Path::new("/workspace/aw.toml")
    );
    let stage = s.tmp().join("stage");
    create_private_dir(&stage.join("tree")).unwrap();
    let snapshot = spec.export(&run, &stage).unwrap();
    assert_eq!(snapshot.sessions, std::slice::from_ref(&native));
    assert_eq!(snapshot.report.hooks, ["approvals".to_owned()].into());
    let tree = stage.join("tree");
    let retained = tree.join(".local/state/aw/sessions").join(id);
    assert!(!retained.join("hooks").exists());
    create_private_dir(&retained.join("hooks/approvals")).unwrap();
    fs::write(retained.join("hooks/approvals/always-by-origin"), "[]").unwrap();
    let dest = s.tmp().join("dest");
    create_private_dir(&dest).unwrap();
    assert!(spec.import(&TrustedBase::resolve(&tree), &dest).is_err());
    let integrity = s.tmp().join("invalid");
    create_private_dir(&integrity.join("tree")).unwrap();
    let blob = root.join("blobs").join("f".repeat(64));
    create_private_dir(blob.parent().unwrap()).unwrap();
    fs::write(&blob, b"private-token").unwrap();
    let secrets = awman::engine::auth::redaction::RedactionSet::new();
    secrets.add(awman::engine::auth::credential::SecretString::new(
        "private-token",
    ));
    let redacted = spec
        .export_redacted(&run, &integrity, Some(&secrets))
        .unwrap();
    assert_eq!(redacted.sessions, std::slice::from_ref(&native));
    let retained_blob = integrity
        .join("tree")
        .join(blob.strip_prefix(&run).unwrap());
    assert_eq!(fs::read(retained_blob).unwrap(), b"***");
    fs::write(&record, vec![b' '; 16385]).unwrap();
    assert_eq!(
        spec.list_sessions(&run).unwrap(),
        std::slice::from_ref(&native)
    );
    assert!(resume_manifest(&run, &native).is_err());
    fs::remove_file(&record).unwrap();
    symlink(&stage, &record).unwrap();
    assert!(spec.list_sessions(&run).unwrap().is_empty());
    assert!(resume_manifest(&run, &native).is_err());
}

/// Each session of a stopped aw run is judged alone, and nothing but history
/// is left in the run tree before its profile can persist.
#[cfg(unix)]
#[test]
fn aw_refuses_one_session_and_purges_the_rest_of_a_stopped_run() {
    use std::fs;
    use std::os::unix::fs::symlink;
    let s = TestSandbox::new();
    let spec = first_party("aw").unwrap().profile_state.unwrap();
    let run = s.tmp().join("run");
    let state = run.join(".local/state/aw");
    let id = |n: u32| format!("0193f3c2-0000-7000-8000-{n:012x}");
    let record = include_str!("../../fixtures/aw/sessions/state/sessions/0193f3c2-0000-7000-8000-00000000000a/session.json");
    let dir = |n: u32| state.join("sessions").join(id(n));
    for n in 1..=9 {
        create_private_dir(&dir(n).join("hooks/gate")).unwrap();
        fs::write(
            dir(n).join("session.json"),
            record.replace("0193f3c2-0000-7000-8000-00000000000a", &id(n)),
        )
        .unwrap();
        fs::write(dir(n).join("conversation.jsonl"), "{\"version\":1}\n{}\n").unwrap();
        fs::write(dir(n).join("hooks/gate/always-by-origin"), "SECRET-VALUE").unwrap();
        fs::write(dir(n).join("lock"), "").unwrap();
    }
    let outside = s.tmp().join("outside");
    create_private_dir(&outside).unwrap();
    fs::write(outside.join("kept"), "host file").unwrap();
    // 2, 3, 4 and 7 have one defect each. Hook state, whatever it is, is none.
    fs::write(dir(2).join("session.json"), "{}").unwrap();
    fs::write(dir(3).join("session.json"), vec![b' '; 16385]).unwrap();
    fs::write(dir(4).join("conversation.jsonl"), "not a header\n").unwrap();
    fs::write(dir(5).join("hooks/loose"), "").unwrap();
    create_private_dir(&dir(6).join("hooks/gate/nested")).unwrap();
    create_private_dir(&dir(7).join("blobs")).unwrap();
    symlink(
        outside.join("kept"),
        dir(7).join("blobs").join("a".repeat(64)),
    )
    .unwrap();
    create_private_dir(&dir(8).join("hooks/kit%3Ajournal\n")).unwrap();
    symlink(&outside, state.join("sessions").join(id(10))).unwrap();
    symlink(&outside, dir(9).join("extra")).unwrap();
    symlink(&outside, state.join("logs")).unwrap();
    create_private_dir(&state.join("trust")).unwrap();
    fs::write(state.join("trust/record.json"), "{}").unwrap();

    fs::remove_dir_all(dir(9).join("hooks")).unwrap();
    symlink(&outside, dir(9).join("hooks")).unwrap();
    let sound = [1, 5, 6, 8, 9].map(|n| NativeSessionId::parse(&id(n)).unwrap());
    let check = |stage: &str| {
        let stage = s.tmp().join(stage);
        create_private_dir(&stage.join("tree")).unwrap();
        let snapshot = spec.export(&run, &stage).unwrap();
        assert_eq!(snapshot.sessions, sound);
        for n in [1, 5, 6, 8, 9] {
            let kept = stage.join("tree/.local/state/aw/sessions").join(id(n));
            let mut names: Vec<_> = fs::read_dir(kept)
                .unwrap()
                .map(|e| e.unwrap().file_name().into_string().unwrap())
                .collect();
            names.sort();
            assert_eq!(names, ["conversation.jsonl", "session.json"]);
        }
        snapshot.report
    };
    let report = check("before");
    assert_eq!(
        report.refused.keys().cloned().collect::<Vec<_>>(),
        [2, 3, 4, 7].map(id)
    );
    // Names only, escaped; what cannot be listed is named too.
    let named = ["(unreadable)", "gate", "kit:journal\\n", "loose"].map(String::from);
    assert_eq!(report.hooks, named.into());
    assert!(!format!("{report:?}").contains("SECRET-VALUE"));

    assert_eq!(spec.purge_excluded(&run, None).unwrap(), report);
    assert_eq!(fs::read(outside.join("kept")).unwrap(), b"host file");
    let names = |dir: &std::path::Path| {
        let mut names: Vec<_> = fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        names.sort();
        names
    };
    assert_eq!(names(&state), ["sessions"]);
    assert_eq!(names(&state.join("sessions")), [1, 5, 6, 8, 9].map(id));
    assert_eq!(names(&dir(9)), ["conversation.jsonl", "session.json"]);
    // A later pass, for example after a crash, reaches the same result.
    assert_eq!(spec.purge_excluded(&run, None).unwrap(), Default::default());
    assert_eq!(check("after"), Default::default());

    // The guest cannot aim the purge at a host directory.
    fs::remove_dir_all(state.join("sessions")).unwrap();
    symlink(&outside, state.join("sessions")).unwrap();
    let _ = spec.purge_excluded(&run, None);
    assert_eq!(fs::read(outside.join("kept")).unwrap(), b"host file");
}

/// Every `env()` value of a manifest joins the redaction set. Ordinary ones
/// such as `1` or `default` occur in every record and conversation, and must
/// neither refuse a session nor rewrite its history. A credential still does.
#[cfg(unix)]
#[test]
fn aw_history_survives_ordinary_env_values() {
    use awman::engine::auth::{credential::SecretString, redaction::RedactionSet};
    use std::fs;
    let s = TestSandbox::new();
    let spec = first_party("aw").unwrap().profile_state.unwrap();
    let run = s.tmp().join("run");
    let id = |n: u32| format!("0193f3c2-0000-7000-8000-{n:012x}");
    let record = include_str!("../../fixtures/aw/sessions/state/sessions/0193f3c2-0000-7000-8000-00000000000a/session.json");
    let dir = |n: u32| run.join(".local/state/aw/sessions").join(id(n));
    let credential = "test-secret-0123456789abcdef";
    let conversation =
        "{\"version\":1}\n{\"role\":\"user\",\"n\":1,\"ok\":true,\"text\":\"default mid-value9 \
                        test-secret-0123456789abcdef\"}\n";
    for n in 1..=2 {
        create_private_dir(&dir(n)).unwrap();
        fs::write(
            dir(n).join("session.json"),
            record.replace("0193f3c2-0000-7000-8000-00000000000a", &id(n)),
        )
        .unwrap();
        fs::write(dir(n).join("conversation.jsonl"), conversation).unwrap();
    }
    // Session 2's record holds the credential itself.
    let leaked = fs::read_to_string(dir(2).join("session.json"))
        .unwrap()
        .replace(
            "\"name\":\"workspace\"",
            &format!("\"name\":\"{credential}\""),
        );
    assert!(leaked.contains(credential));
    fs::write(dir(2).join("session.json"), leaked).unwrap();

    let secrets = RedactionSet::new();
    // `1`, `true`, `default` and `workspace` all occur in the sound record.
    for value in [
        "1",
        "true",
        "default",
        "workspace",
        "mid-value9",
        credential,
    ] {
        secrets.add(SecretString::new(value));
    }
    let stage = s.tmp().join("stage");
    create_private_dir(&stage.join("tree")).unwrap();
    let snapshot = spec.export_redacted(&run, &stage, Some(&secrets)).unwrap();
    assert_eq!(snapshot.sessions, [NativeSessionId::parse(&id(1)).unwrap()]);
    assert_eq!(
        snapshot.report.refused.keys().cloned().collect::<Vec<_>>(),
        [id(2)]
    );
    assert!(!format!("{:?}", snapshot.report).contains(credential));
    let kept = stage.join("tree/.local/state/aw/sessions").join(id(1));
    let json = |path: std::path::PathBuf| -> serde_json::Value {
        serde_json::from_slice(&fs::read(path).unwrap()).unwrap()
    };
    assert_eq!(
        json(kept.join("session.json")),
        json(dir(1).join("session.json"))
    );
    // Short values stay; longer ones are masked.
    assert_eq!(
        fs::read_to_string(kept.join("conversation.jsonl")).unwrap(),
        "{\"version\":1}\n{\"role\":\"user\",\"n\":1,\"ok\":true,\"text\":\"default *** ***\"}\n"
    );
    assert!(!stage
        .join("tree/.local/state/aw/sessions")
        .join(id(2))
        .exists());

    // The purge of a stopped run judges the same way.
    let refused = spec.purge_excluded(&run, Some(&secrets)).unwrap().refused;
    assert_eq!(refused.keys().cloned().collect::<Vec<_>>(), [id(2)]);
    assert!(dir(1).join("session.json").exists());
    assert!(!dir(2).exists());
}

/// The end of an aw run names what was not kept and how to go on, and its
/// sessions open again by a prefix that is theirs alone.
#[cfg(unix)]
#[tokio::test]
async fn an_aw_run_ends_with_its_resume_line_and_resumes_by_prefix() {
    use awman::command::commands::launch_policy::settings_profile::exit_notices;
    use std::fs;
    let s = TestSandbox::new();
    let session = session(&s);
    let runtime = Runtime::new();
    let def = first_party("aw").unwrap();
    let agent = AgentName::new("aw").unwrap();
    let open = |id: Option<&str>| {
        let request = request("review", id);
        let (session, agent, def, runtime) = (&session, &agent, &def, runtime.clone());
        async move {
            let run = AgentRunOptions::default();
            enter(session, agent, &request, &run, def, runtime).await
        }
    };
    let texts = |m: &ProfileManifest| {
        let notices = exit_notices(m, None).into_iter();
        notices.map(|n| n.text).collect::<Vec<_>>()
    };
    const A: &str = "0193f3c2-0000-7000-8000-00000000000a";
    const B: &str = "0193f3c2-0000-7000-8000-00000000000b";
    const LONE: &str = "0193f3c9-0000-7000-8000-00000000000d";
    const BAD: &str = "0193f3c3-0000-7000-8000-00000000000c";
    let record = include_str!("../../fixtures/aw/sessions/state/sessions/0193f3c2-0000-7000-8000-00000000000a/session.json");
    let p = open(None).await.unwrap().unwrap();
    let sessions = p.run_state().run_dir.join(".local/state/aw/sessions");
    for id in [A, B, LONE, BAD] {
        let dir = sessions.join(id);
        for hook in ["status-usage", "journal"] {
            create_private_dir(&dir.join("hooks").join(hook)).unwrap();
            fs::write(dir.join("hooks").join(hook).join("state"), "x").unwrap();
        }
        fs::write(dir.join("session.json"), record.replace(A, id)).unwrap();
        fs::write(dir.join("conversation.jsonl"), "{\"version\":1}\n").unwrap();
    }
    fs::write(sessions.join(BAD).join("conversation.jsonl"), "{}\n").unwrap();
    let m = p
        .leave(runtime.clone(), TurnStateAtExit::Complete)
        .await
        .unwrap();
    let resume = |id: &str| {
        format!(
            "To resume this conversation: awman chat --agent aw --settings-profile review \
             --agent-session {id}"
        )
    };
    // A launch that chose a worktree names it again, quoted for a shell.
    let chosen = exit_notices(&m, Some(std::path::Path::new("/w/it's here")));
    assert!(
        chosen.last().unwrap().text.starts_with(
            "To resume this conversation: awman chat --worktree '/w/it'\\''s here' --agent aw "
        ),
        "{chosen:?}"
    );
    assert_eq!(
        texts(&m),
        [
            format!(
                "These aw sessions were not kept. The others in settings profile review can be \
                 resumed.\n{BAD}: unsafe or unsupported aw session conversation header. Start a \
                 new session or restore a valid profile"
            ),
            "aw conversations were kept without hook state. These hooks start fresh on resume: \
             journal, status-usage"
                .into(),
            resume(A),
            resume(B),
            resume(LONE),
        ]
    );
    for (given, why) in [
        ("0193f3c", "first 8 or more characters"),
        ("0193F3C2", "first 8 or more characters"),
        ("0193f3c2x", "first 8 or more characters"),
        ("last", "first 8 or more characters"),
        ("0193f3c2", "names more than one session"),
        (
            "0193f3c4",
            "settings profile review has no session 0193f3c4",
        ),
        ("0193f3c3", "conversation header"),
    ] {
        let error = open(Some(given)).await.err().unwrap().to_string();
        assert!(error.contains(why), "{given}: {error}");
    }
    // Another profile's sessions are never looked at.
    let other = request("other", Some(A));
    let run = AgentRunOptions::default();
    assert!(enter(&session, &agent, &other, &run, &def, runtime.clone())
        .await
        .is_err());
    let p = open(Some(&LONE[..8])).await.unwrap().unwrap();
    assert_eq!(p.agent_session().unwrap().as_str(), LONE);
    let m = p
        .leave(runtime.clone(), TurnStateAtExit::Complete)
        .await
        .unwrap();
    // Only the session of this run, and nothing was lost this time.
    assert_eq!(texts(&m), [resume(LONE)]);
}

/// A stopped aw run that cannot be reduced to history is discarded at once,
/// and the previous generation stays current.
#[cfg(unix)]
#[tokio::test]
async fn an_aw_run_that_cannot_be_reduced_is_not_left_in_a_closing_profile() {
    use std::fs;
    let s = TestSandbox::new();
    let session = session(&s);
    let runtime = Runtime::new();
    let def = first_party("aw").unwrap();
    let agent = AgentName::new("aw").unwrap();
    let p = enter(
        &session,
        &agent,
        &request("review", None),
        &AgentRunOptions::default(),
        &def,
        runtime.clone(),
    )
    .await
    .unwrap()
    .unwrap();
    let outside = s.tmp().join("outside");
    create_private_dir(&outside).unwrap();
    fs::write(outside.join("kept"), "host file").unwrap();
    let run = p.run_state().run_dir;
    let state = run.join(".local/state/aw");
    create_private_dir(&state.join("trust")).unwrap();
    fs::write(state.join("trust/record.json"), "{}").unwrap();
    std::os::unix::fs::symlink(&outside, state.join("sessions")).unwrap();
    let m = p
        .leave(runtime.clone(), TurnStateAtExit::Complete)
        .await
        .unwrap();
    assert_eq!(m.state, ProfileState::Closing);
    assert!(!run.exists());
    assert_eq!(fs::read(outside.join("kept")).unwrap(), b"host file");
    let generation = m.current_generation;
    let layout = ProfileLayout::new(
        &DataPaths::from_env(session.env()).unwrap(),
        &ProfileRepoBinding::from_session(&session).unwrap(),
        &agent,
        &SettingsProfileName::parse("review").unwrap(),
    );
    let lease = layout.try_lock(Duration::ZERO).unwrap().unwrap();
    let m = reconcile(
        &lease,
        m,
        ReconcileMode::VerifyOnly,
        runtime,
        def.profile_state.as_ref().unwrap(),
        TurnStateAtExit::Unknown,
    )
    .await
    .unwrap();
    assert_eq!(m.state, ProfileState::Inactive);
    assert_eq!(m.current_generation, generation);
}
