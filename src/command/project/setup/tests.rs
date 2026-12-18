//! Full refresh-audit orchestration with a fake runtime whose agent exits
//! with a chosen code (an execution can only be constructed in-crate): a
//! successful audit rebuilds the project base, then every agent image, from
//! the project folder; an agent failure and a rebuild failure are reported
//! apart. Two private repositories with different toolchains are bound.
use super::*;
use crate::command::project::ops::{ProjectDraft, ProjectOperations, RepoDraft, RepoDraftSource};
use crate::command::project::session::{BindingAuthorizer, ProjectSessionBinder};
use crate::data::config::EnvSnapshot;
use crate::data::project::{ProjectRecord, ProjectStore};
use crate::data::session::{AgentHandle, SessionOpenOptions, StaticGitRootResolver};
use crate::engine::agent_runtime::execution::{
    AgentExecution, AgentExitInfo, AgentHandlePreview, AgentInstance, CancelHandle,
    ExecutionBackend,
};
use crate::engine::agent_runtime::frontend::{AgentFrontend, AgentIo};
use crate::engine::agent_runtime::{
    AgentRuntimeEngine, AgentStats, Capabilities, ImageAcquisition, ResolvedAgentOptions,
};
use crate::engine::container::BuildRequest;
use awman_test_support::fixtures::{ConfigTree, RepoBuilder};
use awman_test_support::{TestCase, TestSandbox};
use std::sync::{Arc, Mutex};

struct Exit(Result<i32, &'static str>);
impl ExecutionBackend for Exit {
    fn wait_blocking(self: Box<Self>) -> Result<AgentExitInfo, EngineError> {
        Ok(AgentExitInfo {
            exit_code: self.0.map_err(|error| EngineError::Other(error.into()))?,
            signal: None,
            started_at: awman_time::Utc::now(),
            ended_at: awman_time::Utc::now(),
        })
    }
    fn cancel(&self) -> Result<(), EngineError> {
        Ok(())
    }
    fn cancel_handle(&self) -> CancelHandle {
        CancelHandle::new(|| Ok(()))
    }
}
#[derive(Debug)]
struct TerminalObservation {
    interactive: bool,
    size: Option<(u16, u16)>,
    input: Option<Vec<u8>>,
    resize: Option<(u16, u16)>,
}
#[derive(Clone, Copy, PartialEq, Eq)]
enum SessionFailure {
    Launch,
    Wait,
}
struct Agent {
    exit: i32,
    interactive: bool,
    terminal: Arc<Mutex<Vec<TerminalObservation>>>,
    cancel_wait: Option<Arc<CancelWait>>,
    cancel_on_start: Option<tokio_util::sync::CancellationToken>,
    failure: Option<SessionFailure>,
}
impl AgentInstance for Agent {
    fn handle_preview(&self) -> AgentHandlePreview {
        AgentHandlePreview {
            id: "audit".into(),
            name: "audit".into(),
            image: "audit".into(),
        }
    }
    fn run_with_frontend(
        self: Box<Self>,
        mut frontend: Box<dyn AgentFrontend>,
    ) -> Result<AgentExecution, EngineError> {
        let mut io = frontend.take_io();
        self.terminal.lock().unwrap().push(TerminalObservation {
            interactive: self.interactive,
            size: io.initial_size,
            input: io.stdin_rx.try_recv().ok(),
            resize: io.resize.as_mut().and_then(|rx| rx.try_recv().ok()),
        });
        let _ = io.stdout.send(b"refresh agent ready\r\n".to_vec());
        let _ = io.stderr.send(b"refresh diagnostic\r\n".to_vec());
        if self.failure == Some(SessionFailure::Launch) {
            return Err(EngineError::Other("injected session launch failure".into()));
        }
        frontend.report_status(
            crate::engine::agent_runtime::frontend::AgentStatus::Running {
                container_name: "audit".into(),
            },
        );
        let (tx, _) = tokio::sync::broadcast::channel(4);
        if let Some(cancel) = &self.cancel_on_start {
            cancel.cancel();
        }
        Ok(AgentExecution::new(
            AgentHandle {
                id: "audit".into(),
                name: "audit".into(),
                image_tag: "audit".into(),
                started_at: awman_time::Utc::now(),
            },
            match &self.cancel_wait {
                Some(wait) => Box::new(wait.clone()),
                None => Box::new(Exit(if self.failure == Some(SessionFailure::Wait) {
                    Err("injected session wait failure")
                } else {
                    Ok(self.exit)
                })),
            },
            Arc::new(tx),
            None,
        ))
    }
}

#[derive(Default)]
struct CancelWait {
    cancelled: Mutex<bool>,
    reaped: std::sync::atomic::AtomicBool,
    changed: std::sync::Condvar,
}
impl ExecutionBackend for Arc<CancelWait> {
    fn wait_blocking(self: Box<Self>) -> Result<AgentExitInfo, EngineError> {
        let (cancelled, _) = self
            .changed
            .wait_timeout_while(
                self.cancelled.lock().unwrap(),
                std::time::Duration::from_secs(3),
                |cancelled| !*cancelled,
            )
            .unwrap();
        assert!(
            *cancelled,
            "active refresh must cancel its owned runtime execution"
        );
        self.reaped.store(true, std::sync::atomic::Ordering::SeqCst);
        Box::new(Exit(Ok(130))).wait_blocking()
    }
    fn cancel(&self) -> Result<(), EngineError> {
        *self.cancelled.lock().unwrap() = true;
        self.changed.notify_all();
        Ok(())
    }
    fn cancel_handle(&self) -> CancelHandle {
        let this = self.clone();
        CancelHandle::new(move || this.cancel())
    }
}

/// Records builds/launches; the agent exits with `exit`; builds after
/// the first `succeed_builds` fail.
struct Runtime {
    caps: Capabilities,
    exit: i32,
    succeed_builds: usize,
    builds: Mutex<Vec<BuildRequest>>,
    launches: Mutex<Vec<Option<String>>>,
    argv: Mutex<Vec<Vec<String>>>,
    credential_files: Mutex<Vec<(PathBuf, String)>>,
    source_store: Option<Arc<crate::engine::image_prep::contracts::Store>>,
    audit_edit: Mutex<Option<PathBuf>>,
    terminal: Arc<Mutex<Vec<TerminalObservation>>>,
    cancel_wait: Mutex<Option<Arc<CancelWait>>>,
    cancel_on_start: Mutex<Option<tokio_util::sync::CancellationToken>>,
    cleanup: Mutex<Vec<&'static str>>,
    failure: Mutex<Option<SessionFailure>>,
}
impl AgentRuntimeEngine for Runtime {
    fn protected_git_view(&self) -> bool {
        true
    }
    fn remove_agent_checked(
        &self,
        handle: &crate::data::session::AgentHandle,
        execution: &str,
    ) -> Result<(), crate::engine::error::EngineError> {
        let _ = (handle, execution);
        Err(crate::engine::error::EngineError::NotImplemented(
            "identity-checked agent removal",
        ))
    }
    fn import_image_in(
        &self,
        request: &crate::engine::agent_runtime::ImageImportRequest,
        env: &crate::data::config::env::EnvSnapshot,
        sink: &mut dyn crate::data::message::UserMessageSink,
        cancel: &crate::engine::oci::CancelToken,
    ) -> Result<crate::engine::agent_runtime::ImportedImage, crate::engine::error::EngineError>
    {
        let _ = env;
        self.import_image_cancellable(request, sink, cancel)
    }
    fn ready_agent(
        &self,
        _: &str,
        _: crate::engine::agent_runtime::ReadyAgentOptions,
        _: &mut dyn UserMessageSink,
    ) -> Result<(), EngineError> {
        Ok(())
    }
    fn probe_agent_cli_version(
        &self,
        _tag: &str,
        _pin: &crate::engine::agent::definition::CliMajorRequirement,
    ) -> crate::engine::container::agent_version::CliVersionStatus {
        crate::engine::container::agent_version::CliVersionStatus::Unknown {
            reason: format!("{} cannot probe images", self.runtime_name()),
        }
    }
    fn image_exists(&self, tag: &str) -> Result<bool, EngineError> {
        match &self.source_store {
            Some(store) => store.image_exists(tag),
            None => Ok(true),
        }
    }
    fn import_image(
        &self,
        request: &crate::engine::agent_runtime::ImageImportRequest,
        sink: &mut dyn UserMessageSink,
    ) -> Result<crate::engine::agent_runtime::ImportedImage, EngineError> {
        self.source_store
            .as_ref()
            .expect("import runtime")
            .import_image(request, sink)
    }
    fn image_home_dir(&self, _: &str) -> Result<Option<String>, EngineError> {
        Ok(Some("/home/awman".into()))
    }
    fn inspect_image(
        &self,
        tag: &str,
    ) -> Result<Option<crate::engine::container::runtime::ImageMetadata>, EngineError> {
        Ok(Some(crate::engine::container::runtime::ImageMetadata {
            id: format!("sha256:{}", "a".repeat(64)),
            manifest_digest: None,
            tags: vec![tag.into()],
            labels: self
                .builds
                .lock()
                .unwrap()
                .iter()
                .rev()
                .find(|build| build.reference == tag)
                .map(|build| build.labels.clone())
                .unwrap_or_default(),
            size_bytes: 0,
        }))
    }
    fn build_image(
        &self,
        request: &BuildRequest,
        _: &mut dyn FnMut(&str),
    ) -> Result<(), EngineError> {
        assert!(
            self.source_store.is_none(),
            "builtin must use the source builder"
        );
        let mut builds = self.builds.lock().unwrap();
        builds.push(request.clone());
        if builds.len() > self.succeed_builds {
            return Err(EngineError::Container("toolchain unavailable".into()));
        }
        Ok(())
    }
    fn runtime_name(&self) -> &'static str {
        "test"
    }
    fn display_name(&self) -> &'static str {
        "fake runtime"
    }
    fn capabilities(&self) -> &Capabilities {
        &self.caps
    }
    fn is_available(&self) -> bool {
        true
    }
    fn build(&self, options: ResolvedAgentOptions) -> Result<Box<dyn AgentInstance>, EngineError> {
        let ResolvedAgentOptions::Container(options) = options else {
            panic!("container paradigm");
        };
        self.argv.lock().unwrap().push(
            crate::engine::container::AgentArgv::from_options(&options)
                .unwrap()
                .append_to(options.entrypoint.as_ref().unwrap().0.clone()),
        );
        if let Some(path) = self.audit_edit.lock().unwrap().as_ref() {
            std::fs::write(path, "FROM scratch\nRUN echo refreshed\n").unwrap();
        }
        if let Some(store) = &self.source_store {
            assert_eq!(
                store.imports.lock().unwrap().len(),
                1,
                "import before audit"
            );
            if self.succeed_builds == 2 {
                store
                    .fail_build
                    .store(true, std::sync::atomic::Ordering::SeqCst);
            }
        }
        self.launches
            .lock()
            .unwrap()
            .push(options.seeded_prompt.clone());
        self.credential_files
            .lock()
            .unwrap()
            .extend(options.refreshable_credentials.iter().map(|credential| {
                (
                    credential.staged_path.clone(),
                    std::fs::read_to_string(&credential.staged_path).unwrap(),
                )
            }));
        Ok(Box::new(Agent {
            exit: self.exit,
            interactive: options.interactive,
            terminal: self.terminal.clone(),
            cancel_wait: self.cancel_wait.lock().unwrap().clone(),
            cancel_on_start: self.cancel_on_start.lock().unwrap().clone(),
            failure: *self.failure.lock().unwrap(),
        }))
    }
    fn list_running(&self, _: &Session) -> Result<Vec<AgentHandle>, EngineError> {
        Ok(Vec::new())
    }
    fn list_running_all(&self) -> Result<Vec<AgentHandle>, EngineError> {
        Ok(Vec::new())
    }
    fn list_running_with_name_prefix(&self, _: &str) -> Result<Vec<AgentHandle>, EngineError> {
        Ok(Vec::new())
    }
    fn stats(&self, _: &AgentHandle) -> Result<AgentStats, EngineError> {
        unreachable!()
    }
    fn stop(&self, _: &AgentHandle) -> Result<(), EngineError> {
        self.cleanup.lock().unwrap().push("stop");
        Ok(())
    }
    fn remove_agent(&self, _: &str) -> Result<(), EngineError> {
        self.cleanup.lock().unwrap().push("remove");
        Ok(())
    }
    fn attach(&self, _: &AgentHandle) -> Result<Box<dyn AgentInstance>, EngineError> {
        unreachable!()
    }
}

struct Null;
impl UserMessageSink for Null {
    fn write_message(&mut self, _: UserMessage) {}
    fn replay_queued(&mut self) {}
}
impl AgentFrontend for Null {
    fn report_status(&mut self, _: crate::engine::agent_runtime::frontend::AgentStatus) {}
    fn report_progress(&mut self, _: crate::engine::agent_runtime::frontend::AgentProgress) {}
    fn take_io(&mut self) -> AgentIo {
        let (stdout, _) = tokio::sync::mpsc::unbounded_channel();
        let (stderr, _) = tokio::sync::mpsc::unbounded_channel();
        let (stdin_tx, stdin_rx) = tokio::sync::mpsc::unbounded_channel();
        AgentIo {
            stdout,
            stderr,
            stdin_tx,
            stdin_rx,
            resize: None,
            initial_size: None,
        }
    }
}
/// Accepts the audit when asked.
#[derive(Default)]
struct Accept {
    existing: Option<String>,
    audits: usize,
    exits: Vec<i32>,
    summaries: Vec<InitSummary>,
    cancel: Option<tokio_util::sync::CancellationToken>,
    cancel_on_start: bool,
}
impl UserMessageSink for Accept {
    fn write_message(&mut self, _: UserMessage) {}
    fn replay_queued(&mut self) {}
}
impl AgentImageFrontend for Accept {
    /// Counts audits and records their exits; cancels on start when asked.
    fn audit_session(
        &mut self,
        _: crate::data::launch_metadata::LaunchFacts,
    ) -> crate::engine::agent::AuditSession<'_> {
        self.audits += 1;
        crate::engine::agent::AuditSession {
            io: Box::new(Null),
            lifecycle: Box::new(AcceptLifecycle(self)),
        }
    }
    fn report_step_status(&mut self, _: &SetupStep, _: StepStatus) {}
    fn container_frontend(&mut self) -> Box<dyn AgentFrontend> {
        Box::new(Null)
    }
}
struct AcceptLifecycle<'a>(&'a mut Accept);
impl crate::engine::agent_runtime::session::SessionFrontend for AcceptLifecycle<'_> {
    fn started(&mut self, _: &AgentExecution) {
        if self.0.cancel_on_start {
            self.0.cancel.as_ref().unwrap().cancel();
        }
    }
    fn stop_failed(&mut self, _: &EngineError) {}
    fn drain_output(
        &mut self,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send + '_>> {
        Box::pin(async {})
    }
    fn finished(&mut self, code: i32) {
        self.0.exits.push(code);
    }
}
impl InitFrontend for Accept {
    fn ask_replace_aspec(&mut self) -> Result<bool, EngineError> {
        unreachable!("never offered for project setup")
    }
    fn ask_run_audit(&mut self) -> Result<bool, EngineError> {
        Ok(true)
    }
    fn ask_work_items_setup(&mut self) -> Result<Option<WorkItemsConfig>, EngineError> {
        Ok(None)
    }
    fn ask_dockerfile_setup(
        &mut self,
        _: &Prompt<DockerfileSetupChoice>,
        _: &Path,
        _: &str,
    ) -> Result<DockerfileSetupDecision, EngineError> {
        Ok(self
            .existing
            .clone()
            .map(DockerfileSetupDecision::UseExisting)
            .unwrap_or(DockerfileSetupDecision::CreateNew))
    }
    fn report_phase(&mut self, _: &InitPhase) {}
    fn report_summary(&mut self, summary: &InitSummary) {
        self.summaries.push(summary.clone());
    }
}

impl crate::engine::ready::ReadyFrontend for Accept {
    fn ask_create_dockerfile(&mut self, _: &Path) -> Result<bool, EngineError> {
        Ok(true)
    }
    fn report_phase(&mut self, _: &crate::engine::ready::ReadyPhase) {}
    fn report_summary(&mut self, _: &crate::data::ready_summary::ReadySummary) {}
}
impl crate::command::commands::agent_trust::AgentTrustFrontend for Accept {}

struct Ping;
#[async_trait::async_trait]
impl crate::engine::ready::ReadyHostPing for Ping {
    async fn ping(
        &self,
        _: &crate::engine::agent::ResolvedAgent,
    ) -> crate::engine::ready::LocalAgentPingResult {
        crate::engine::ready::LocalAgentPingResult::Ok {
            greeting: "Hello".into(),
            response: "Hi".into(),
        }
    }
}

struct World {
    _s: TestSandbox,
    record: ProjectRecord,
    session: Session,
    engines: Engines,
    runtime: Arc<Runtime>,
}

fn world(name: &'static str, exit: i32, succeed_builds: usize) -> World {
    world_with_source(name, exit, succeed_builds, None)
}

fn world_with_source(
    name: &'static str,
    exit: i32,
    succeed_builds: usize,
    source: Option<(crate::data::config::image_source::ImageSourceSpec, bool)>,
) -> World {
    world_for_setup(name, exit, succeed_builds, source, SetupSource::Project)
}

fn world_for_setup(
    name: &'static str,
    exit: i32,
    succeed_builds: usize,
    source: Option<(crate::data::config::image_source::ImageSourceSpec, bool)>,
    setup_source: SetupSource,
) -> World {
    let s = crate::data::project::testing::sandbox(TestCase::component(name));
    #[cfg(windows)]
    crate::engine::git::transport::install_windows_spawn(awman_host_shims::spawn_git);
    ConfigTree::new()
        .global(serde_json::json!({"agents": {"auth": {"refresh": {"enabled": false}}}}))
        .write(&s, None);
    let env = EnvSnapshot::from_full_env(
        s.env()
            .iter()
            .map(|(k, v)| {
                (
                    k.to_string_lossy().into_owned(),
                    v.to_string_lossy().into_owned(),
                )
            })
            .collect(),
    );
    let api = RepoBuilder::new(&s, "api")
        .file("Cargo.toml", "[package]\n")
        .init();
    let web = RepoBuilder::new(&s, "web")
        .file("package.json", "{}\n")
        .init();
    let store = ProjectStore::from_env(&env).unwrap();
    let git = crate::engine::git::GitEngine::with_env(env.clone());
    let record = ProjectOperations::new(&store, &git, &env, BindingAuthorizer::LocalOwner)
        .create(&ProjectDraft {
            name: "Payments".into(),
            repos: [api.path(), web.path()]
                .iter()
                .map(|p| RepoDraft {
                    slug: None,
                    source: RepoDraftSource::Local {
                        path: p.to_path_buf(),
                    },
                    mount_scope: None,
                })
                .collect(),
            primary: 0,
            setup_source,
            default_agent: None,
        })
        .unwrap()
        .record;
    if let Some((source, enabled)) = &source {
        let path = record.dir.join("config.json");
        let mut config: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        config["runtime"] = serde_json::json!({"builtin": {
            "imageSource": source, "builder": {"enabled": enabled}
        }});
        std::fs::write(path, serde_json::to_vec_pretty(&config).unwrap()).unwrap();
    }
    let binder = ProjectSessionBinder::new(&store, &git).with_env(&env);
    let owner = BindingAuthorizer::LocalOwner;
    let (membership, pin) = binder
        .membership_for_tab(record.metadata.id, None, None, &owner)
        .unwrap();
    let primary = pin.primary_binding().host_root.clone();
    let mut session = Session::open_or_workdir_fallback(
        primary.clone(),
        &StaticGitRootResolver::new(&primary),
        SessionOpenOptions {
            env: Some(env.clone()),
            project: Some(membership),
            ..Default::default()
        },
    )
    .unwrap();
    binder.pin_for_invocation(&mut session, &owner).unwrap();
    let base = crate::data::image_tags::setup_project_image_tag(&session.setup_root());
    std::fs::create_dir_all(session.setup_root().path().join(".awman")).unwrap();
    for agent in ["claude", "codex"] {
        std::fs::write(
            session
                .setup_root()
                .path()
                .join(format!(".awman/Dockerfile.{agent}")),
            format!("FROM {base}\nRUN echo {agent}\n"),
        )
        .unwrap();
    }
    let runtime = Arc::new(Runtime {
        caps: Capabilities {
            arbitrary_host_mounts: true,
            kit_declarative: false,
            has_image_store: true,
            image_acquisition: if source.is_some() {
                ImageAcquisition::Import
            } else {
                ImageAcquisition::Build
            },
            per_launch_vm_settings: false,
            reports_resource_stats: false,
        },
        exit,
        succeed_builds,
        builds: Default::default(),
        launches: Default::default(),
        argv: Default::default(),
        credential_files: Default::default(),
        terminal: Default::default(),
        cancel_wait: Default::default(),
        cancel_on_start: Default::default(),
        cleanup: Default::default(),
        failure: Default::default(),
        audit_edit: Mutex::new(
            source
                .as_ref()
                .map(|_| session.setup_root().path().join("Dockerfile.dev")),
        ),
        source_store: source
            .map(|_| Arc::new(crate::engine::image_prep::contracts::Store::default())),
    });
    let dyn_runtime: Arc<dyn AgentRuntimeEngine> = runtime.clone();
    let auth = crate::data::fs::AuthPathResolver::at_home(s.home());
    let overlay = Arc::new(crate::engine::overlay::OverlayEngine::with_auth_resolver(
        auth.clone(),
    ));
    let placeholder = Session::open_at_directory_root(s.work(), Default::default()).unwrap();
    let engines = Engines {
        runtime: dyn_runtime.clone(),
        container_runtime: None,
        sandbox_runtime: None,
        git_engine: Arc::new(git),
        overlay_engine: overlay.clone(),
        auth_engine: Arc::new(crate::engine::auth::AuthEngine::with_paths(
            auth,
            crate::data::fs::ApiPaths::from_env(&env).unwrap(),
        )),
        agent_engine: Arc::new(crate::engine::agent::AgentEngine::new(overlay, dyn_runtime)),
        workflow_state_store: Arc::new(crate::data::WorkflowStateStore::new(&placeholder)),
        credential_monitor: None,
        global_config: Arc::new(
            serde_json::from_value(serde_json::json!({
                "agents": {"auth": {"refresh": {"enabled": false}}}
            }))
            .unwrap(),
        ),
        ephemeral_secrets: Arc::new(Default::default()),
        lease_workflow_review: None,
    };
    World {
        _s: s,
        record,
        session,
        engines,
        runtime,
    }
}

async fn run(w: &World) -> ProjectSetupOutcome {
    run_flags(
        w,
        ProjectSetupFlags {
            audit: None,
            build: false,
            agent: Some("claude".into()),
        },
    )
    .await
}

async fn run_flags(w: &World, flags: ProjectSetupFlags) -> ProjectSetupOutcome {
    let mut command = ProjectSetupCommand::new(flags, w.engines.clone(), w.session.clone());
    if let Some(store) = &w.runtime.source_store {
        command = command.with_local_builder(store.clone());
    }
    let mut frontend = Accept::default();
    let outcome = command.run_with_frontend(&mut frontend).await.unwrap();
    assert_eq!(frontend.summaries.len(), 1);
    if !w.runtime.launches.lock().unwrap().is_empty() {
        assert_eq!(frontend.audits, 1);
        assert!(w.runtime.terminal.lock().unwrap()[0].interactive);
        assert_eq!(frontend.exits, [w.runtime.exit]);
    }
    outcome
}

fn references(w: &World) -> Vec<String> {
    w.runtime
        .builds
        .lock()
        .unwrap()
        .iter()
        .map(|b| {
            assert_eq!(b.context, w.record.dir, "project folder is the context");
            b.reference.clone()
        })
        .collect()
}

/// The share and release journeys for one frontend kind; one kind per test
/// keeps each well inside the per-test deadline.
macro_rules! session_terminal_tests {
    ($($kind:expr => $share:ident, $release:ident;)*) => {$(
        #[tokio::test(flavor = "multi_thread")]
        async fn $share() {
            assert_session_terminal(
                concat!("command::project::setup::orchestration_tests::", stringify!($share)),
                $kind,
                &[(0, false, None), (1, false, None)],
            )
            .await;
        }

        #[tokio::test(flavor = "multi_thread")]
        async fn $release() {
            assert_session_terminal(
                concat!("command::project::setup::orchestration_tests::", stringify!($release)),
                $kind,
                &[
                    (130, true, None),
                    (1, false, Some(SessionFailure::Launch)),
                    (1, false, Some(SessionFailure::Wait)),
                ],
            )
            .await;
        }
    )*};
}

session_terminal_tests! {
    crate::command::dispatch::catalogue::FrontendKind::Tui =>
        refresh_and_exec_prompt_share_the_project_agent_terminal_tui,
        refresh_and_exec_prompt_release_terminal_on_cancellation_and_runtime_errors_tui;
    crate::command::dispatch::catalogue::FrontendKind::RELAYED_TUI =>
        refresh_and_exec_prompt_share_the_project_agent_terminal_relayed_tui,
        refresh_and_exec_prompt_release_terminal_on_cancellation_and_runtime_errors_relayed_tui;
    crate::command::dispatch::catalogue::FrontendKind::Cli =>
        refresh_and_exec_prompt_share_the_project_agent_terminal_cli,
        refresh_and_exec_prompt_release_terminal_on_cancellation_and_runtime_errors_cli;
    crate::command::dispatch::catalogue::FrontendKind::RELAYED_CLI =>
        refresh_and_exec_prompt_share_the_project_agent_terminal_relayed_cli,
        refresh_and_exec_prompt_release_terminal_on_cancellation_and_runtime_errors_relayed_cli;
}

/// One frontend kind per test, so each stays well inside the per-test
/// deadline: the transport matrix is the set of these tests.
async fn assert_session_terminal(
    name: &'static str,
    kind: crate::command::dispatch::catalogue::FrontendKind,
    scenarios: &[(i32, bool, Option<SessionFailure>)],
) {
    use crate::command::dispatch::{catalogue::FrontendKind, Dispatch};
    use crate::command::instance::{
        feeds::{ContainerSlotEvent, TabCommandFeeds},
        frontend::{DialogChannels, InstanceCommandFrontend},
    };
    {
        for &(exit, cancel_on_start, failure) in scenarios {
            // The transport matrix covers exits and cancellation. Exercise
            // the shared runner's error boundaries once through a real tab.
            if failure.is_some() && kind != FrontendKind::Tui {
                continue;
            }
            for (command, path) in [
                ("ready --refresh --agent codex", &["ready"][..]),
                (
                    "exec prompt --agent codex 'inspect both repos'",
                    &["exec", "prompt"][..],
                ),
            ] {
                let w = world(name, exit, usize::MAX);
                *w.runtime.failure.lock().unwrap() = failure;
                let feeds = TabCommandFeeds::new();
                let cancel = feeds.command_cancel.clone();
                let wait = Arc::new(CancelWait::default());
                if cancel_on_start {
                    *w.runtime.cancel_wait.lock().unwrap() = Some(wait.clone());
                    *w.runtime.cancel_on_start.lock().unwrap() = Some(cancel.clone());
                }
                let events = feeds.container.events.clone();
                let log = feeds.status_log.clone();
                let (requests, _requests_rx) = std::sync::mpsc::channel();
                let (_responses, responses_rx) = std::sync::mpsc::channel();
                let (stdout, mut output) = tokio::sync::mpsc::unbounded_channel();
                let (stdin_tx, stdin_rx) = tokio::sync::mpsc::unbounded_channel();
                let (resize_tx, resize_rx) = tokio::sync::mpsc::unbounded_channel();
                stdin_tx.send(b"inspect both repos\r".to_vec()).unwrap();
                resize_tx.send((120, 40)).unwrap();
                let frontend = InstanceCommandFrontend::new(
                    crate::command::dispatch::parsed_input::parse(
                        command,
                        crate::command::dispatch::catalogue::CommandCatalogue::get(),
                    )
                    .unwrap(),
                    DialogChannels::new(requests, responses_rx),
                    AgentIo {
                        stdout: stdout.clone(),
                        stderr: stdout,
                        stdin_tx,
                        stdin_rx,
                        resize: Some(resize_rx),
                        initial_size: Some((103, 37)),
                    },
                    feeds,
                )
                .with_kind(kind)
                .with_input_available(true);
                let outcome = Dispatch::new(
                    frontend,
                    Arc::new(tokio::sync::RwLock::new(w.session.clone())),
                    w.engines.clone(),
                )
                .with_cancellation(cancel)
                .run_command(path)
                .await;
                if path == ["ready"] {
                    assert_codex_refresh_argv(&w);
                }
                let expected = if cancel_on_start && path == ["ready"] {
                    1
                } else {
                    exit
                };
                if failure.is_some() && path == ["exec", "prompt"] {
                    assert!(outcome
                        .unwrap_err()
                        .to_string()
                        .contains("injected session"));
                } else {
                    assert_eq!(
                        outcome.unwrap().exit_code(),
                        expected,
                        "{kind:?}: {command}"
                    );
                }
                if cancel_on_start {
                    assert!(wait.reaped.load(std::sync::atomic::Ordering::SeqCst));
                    assert_eq!(*w.runtime.cleanup.lock().unwrap(), ["stop", "remove"]);
                }
                let observed = w.runtime.terminal.lock().unwrap();
                assert_eq!(observed.len(), 1, "exactly one launch: {command}");
                assert!(observed[0].interactive);
                assert_eq!(observed[0].size, Some((103, 37)), "{kind:?}");
                assert_eq!(
                    observed[0].input.as_deref(),
                    Some(b"inspect both repos\r".as_slice())
                );
                assert_eq!(observed[0].resize, Some((120, 40)));
                assert_eq!(output.try_recv().unwrap(), b"refresh agent ready\r\n");
                assert_eq!(output.try_recv().unwrap(), b"refresh diagnostic\r\n");
                let events = events.lock().unwrap();
                assert!(events.iter().any(|event| matches!(
                    event,
                    ContainerSlotEvent::LaunchDescribed { .. }
                        | ContainerSlotEvent::SequentialLaunched { .. }
                )));
                if failure != Some(SessionFailure::Launch) {
                    assert!(events.iter().any(|event| matches!(event, ContainerSlotEvent::SequentialRunning { container_name, .. } if container_name == "audit")));
                }
                assert!(events.iter().any(|event| matches!(event, ContainerSlotEvent::SequentialExited { exit_code, .. } if *exit_code == exit)));
                assert_eq!(
                    w.runtime.builds.lock().unwrap().len(),
                    if path == ["exec", "prompt"] {
                        2
                    } else if exit == 0 {
                        5
                    } else {
                        2
                    },
                    "rebuild only after success"
                );
                if exit != 0 && path == ["ready"] {
                    assert!(log.lock().unwrap().iter().any(|line| line.text.contains(
                        if cancel_on_start {
                            "cancelled"
                        } else if failure.is_some() {
                            "injected session"
                        } else {
                            "exited with code 1"
                        }
                    )));
                }
            }
        }
    }
}

fn assert_codex_refresh_argv(w: &World) {
    let launches = w.runtime.argv.lock().unwrap();
    assert_eq!(launches.len(), 1);
    let argv = &launches[0];
    for pair in [
        ["--sandbox", "workspace-write"],
        ["--config", "approval_policy=\"on-request\""],
        ["--add-dir", "/workspace/repos/web"],
        ["--add-dir", "/awman/project"],
    ] {
        assert!(argv.windows(2).any(|args| args == pair), "{argv:?}");
    }
    assert!(!argv
        .iter()
        .any(|arg| arg == "--dangerously-bypass-approvals-and-sandbox"));
}

/// Frontend-owned journeys reuse this private project/runtime fixture.
pub(crate) async fn assert_headless_refresh<F: crate::command::dispatch::DispatchFrontend>(
    name: &'static str,
    frontend: F,
    path: &[&str],
) {
    let w = world(name, 0, usize::MAX);
    let outcome = crate::command::dispatch::Dispatch::new(
        frontend,
        Arc::new(tokio::sync::RwLock::new(w.session.clone())),
        w.engines.clone(),
    )
    .run_command(path)
    .await
    .unwrap();
    assert_eq!(outcome.exit_code(), 0);
    assert_codex_refresh_argv(&w);
    let observed = w.runtime.terminal.lock().unwrap();
    assert_eq!(observed.len(), 1);
    assert!(
        !observed[0].interactive,
        "{path:?}: headless argv and piped I/O must agree"
    );
    assert_eq!(observed[0].size, None);
}

#[tokio::test(flavor = "multi_thread")]
async fn choosing_an_existing_recipe_updates_the_plan_before_leasing_and_building() {
    let w = world("command::project::setup::orchestration_tests::choosing_an_existing_recipe_updates_the_plan_before_leasing_and_building", 0, usize::MAX);
    std::fs::remove_file(w.record.dir.join("Dockerfile.dev")).unwrap();
    std::fs::write(w.record.dir.join("custom.dev"), "FROM scratch\n").unwrap();
    let mut frontend = Accept {
        existing: Some("custom.dev".into()),
        ..Default::default()
    };
    let outcome = ProjectSetupCommand::new(
        ProjectSetupFlags {
            audit: Some(true),
            agent: Some("claude".into()),
            ..Default::default()
        },
        w.engines.clone(),
        w.session.clone(),
    )
    .run_with_frontend(&mut frontend)
    .await
    .unwrap();
    assert_eq!(outcome.audit, AuditOutcome::Completed);
    let prompt = w.runtime.launches.lock().unwrap()[0].clone().unwrap();
    assert!(prompt.contains("/awman/project/custom.dev"), "{prompt}");
    assert!(!w.record.dir.join("Dockerfile.dev").exists());
    let record = ProjectStore::from_env(w.session.env())
        .unwrap()
        .find(w.record.metadata.id)
        .unwrap();
    assert_eq!(
        record.settings.runtime.unwrap().dockerfile.as_deref(),
        Some("custom.dev")
    );
    // Every base build ran from a staged copy of exactly the chosen recipe:
    // its inputs label is the hash of custom.dev's bytes.
    let chosen = crate::engine::image_prep::project_inputs_from_disk(
        &w.record.dir,
        &w.record.dir.join("custom.dev"),
    )
    .unwrap()
    .unwrap();
    let builds = w.runtime.builds.lock().unwrap();
    let base: Vec<_> = builds
        .iter()
        .filter(|r| {
            r.reference == crate::data::image_tags::setup_project_image_tag(&w.session.setup_root())
        })
        .collect();
    assert!(!base.is_empty());
    assert!(base.iter().all(|r| {
        r.staged_recipe.as_deref() == Some(r.dockerfile.as_path())
            && r.labels.get(crate::data::image_inputs::INPUTS_LABEL)
                == Some(&chosen.as_str().to_string())
    }));
}

/// A Default tab, then a named project's primary tab where projects run:
/// named projects are Unix-only (`ready` refuses them on Windows).
fn default_then_named_tabs() -> impl Iterator<Item = bool> {
    [false, true]
        .into_iter()
        .filter(|named| cfg!(unix) || !named)
}

#[tokio::test(flavor = "multi_thread")]
async fn init_refresh_honors_inherited_recipe_for_default_and_primary_project_tabs() {
    use crate::command::commands::{
        init::{InitCommand, InitCommandFlags},
        Command,
    };
    for named in default_then_named_tabs() {
        let mut w = world_for_setup("command::project::setup::orchestration_tests::init_refresh_honors_inherited_recipe_for_default_and_primary_project_tabs", 0, usize::MAX, None, SetupSource::PrimaryRepo);
        ConfigTree::new().global(serde_json::json!({"runtime":{"dockerfile":"inherited.dev"},"agents":{"auth":{"refresh":{"enabled":false}}}})).write(&w._s, None);
        if named {
            let record = ProjectStore::from_env(w.session.env())
                .unwrap()
                .find(w.record.metadata.id)
                .unwrap();
            w.session
                .pin_project(w.session.project().unwrap().clone(), &record)
                .unwrap();
            let scope =
                project_refresh_scope(&w.session, &w.engines, &AgentName::new("claude").unwrap())
                    .unwrap();
            for repo in scope.plan.repos() {
                assert_eq!(
                    repo.access.is_read_only(),
                    repo.binding != scope.plan.pin().primary
                );
            }
        } else {
            w.session = Session::open_at_directory_root(
                w.session.git_root().to_path_buf(),
                SessionOpenOptions {
                    env: Some(w.session.env().clone()),
                    ..Default::default()
                },
            )
            .unwrap();
        }
        let outcome = InitCommand::new(
            InitCommandFlags {
                agent: "claude".into(),
                aspec: false,
            },
            w.engines.clone(),
            w.session.clone(),
        )
        .run_with_frontend(Box::new(Accept::default()))
        .await
        .unwrap();
        assert_eq!(outcome.summary.audit, StepStatus::Done);
        assert!(w.session.git_root().join("inherited.dev").is_file());
        assert!(!w.session.git_root().join("Dockerfile.dev").exists());
        let prompt = w.runtime.launches.lock().unwrap()[0].clone().unwrap();
        let expected = if named {
            "/workspace/repos/api/inherited.dev"
        } else {
            "/workspace/inherited.dev"
        };
        assert!(prompt.contains(expected), "{prompt}");
        if named {
            assert!(prompt.contains("/workspace/repos/web"));
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn ready_refresh_runs_and_reports_failures_in_default_and_primary_project_tabs() {
    use crate::command::commands::{
        ready::{ReadyCommand, ReadyCommandFlags},
        Command,
    };
    use crate::command::dispatch::CommandOutcome;
    for named in default_then_named_tabs() {
        for (exit, succeed_builds) in [(0, usize::MAX), (7, usize::MAX), (0, 0), (0, 1)] {
            let mut w = world_for_setup("command::project::setup::orchestration_tests::ready_refresh_runs_and_reports_failures_in_default_and_primary_project_tabs", exit, succeed_builds, None, SetupSource::PrimaryRepo);
            if !named {
                w.session = Session::open_at_directory_root(
                    w.session.git_root().to_path_buf(),
                    SessionOpenOptions {
                        env: Some(w.session.env().clone()),
                        ..Default::default()
                    },
                )
                .unwrap();
            }
            let recipe = w.session.git_root().join("Dockerfile.dev");
            std::fs::write(&recipe, "FROM scratch\n").unwrap();
            *w.runtime.audit_edit.lock().unwrap() = Some(recipe);
            let outcome = ReadyCommand::new(
                ReadyCommandFlags {
                    refresh: true,
                    agent: Some("claude".into()),
                    ..Default::default()
                },
                w.engines.clone(),
                w.session.clone(),
            )
            .with_host_ping(Arc::new(Ping))
            .run_with_frontend(Box::new(Accept::default()))
            .await
            .unwrap();
            let success = exit == 0 && succeed_builds == usize::MAX;
            assert_eq!(outcome.ready, success, "{outcome:?}");
            assert_eq!(w.runtime.launches.lock().unwrap().len(), 1);
            if success {
                assert_eq!(outcome.image_rebuild, StepStatus::Done);
                assert_eq!(
                    w.runtime.builds.lock().unwrap().len(),
                    3,
                    "base and both agents after the audit"
                );
            } else if exit == 0 {
                assert_eq!(outcome.audit, StepStatus::Done);
                assert!(matches!(outcome.image_rebuild, StepStatus::Failed(_)));
                if succeed_builds == 0 {
                    assert_eq!(w.runtime.builds.lock().unwrap().len(), 1);
                }
            } else {
                assert!(matches!(outcome.audit, StepStatus::Failed(_)));
                assert_eq!(outcome.image_rebuild, StepStatus::Skipped);
                assert!(w.runtime.builds.lock().unwrap().is_empty());
            }
            assert_eq!(
                CommandOutcome::Ready(outcome).exit_code(),
                i32::from(!success)
            );
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn cancelled_refresh_does_not_launch_or_report_success() {
    let w = world("command::project::setup::orchestration_tests::cancelled_refresh_does_not_launch_or_report_success", 0, usize::MAX);
    let cancel = tokio_util::sync::CancellationToken::new();
    cancel.cancel();
    let mut frontend = Accept::default();
    let outcome = ProjectSetupCommand::new(
        ProjectSetupFlags {
            audit: Some(true),
            ..Default::default()
        },
        w.engines.clone(),
        w.session.clone(),
    )
    .with_cancellation(cancel)
    .run_with_frontend(&mut frontend)
    .await
    .unwrap();
    assert_eq!(outcome.audit, AuditOutcome::Cancelled);
    assert!(matches!(frontend.summaries[0].audit, StepStatus::Failed(_)));
    assert!(w.runtime.launches.lock().unwrap().is_empty());
    assert!(w.store_ok());
}

#[tokio::test(flavor = "multi_thread")]
async fn cancelling_a_running_refresh_stops_the_agent_and_never_rebuilds() {
    let w = world("command::project::setup::orchestration_tests::cancelling_a_running_refresh_stops_the_agent_and_never_rebuilds", 0, usize::MAX);
    let wait = Arc::new(CancelWait::default());
    *w.runtime.cancel_wait.lock().unwrap() = Some(wait.clone());
    let cancel = tokio_util::sync::CancellationToken::new();
    let mut frontend = Accept {
        cancel: Some(cancel.clone()),
        cancel_on_start: true,
        ..Default::default()
    };
    let outcome = ProjectSetupCommand::new(
        ProjectSetupFlags {
            audit: Some(true),
            ..Default::default()
        },
        w.engines.clone(),
        w.session.clone(),
    )
    .with_cancellation(cancel)
    .run_with_frontend(&mut frontend)
    .await
    .unwrap();
    assert_eq!(outcome.audit, AuditOutcome::Cancelled);
    assert_eq!(
        frontend.exits,
        [crate::data::command_status::CANCELLED_EXIT_CODE]
    );
    assert_eq!(w.runtime.builds.lock().unwrap().len(), 2);
    assert_eq!(w.runtime.terminal.lock().unwrap().len(), 1);
    assert!(
        *wait.cancelled.lock().unwrap(),
        "backend received cancellation"
    );
    assert!(wait.reaped.load(std::sync::atomic::Ordering::SeqCst));
    assert_eq!(*w.runtime.cleanup.lock().unwrap(), ["stop", "remove"]);
    assert!(w.store_ok());
}

#[tokio::test(flavor = "multi_thread")]
async fn import_only_sources_never_claim_to_have_rebuilt_audited_images() {
    use crate::data::config::image_source::ImageSourceSpec;
    for source in [
        (ImageSourceSpec::AppleStore { reference: None }, false),
        (
            ImageSourceSpec::Registry {
                registry: None,
                reference: None,
            },
            true,
        ),
    ] {
        let w = world_with_source("command::project::setup::orchestration_tests::import_only_sources_never_claim_to_have_rebuilt_audited_images", 0, usize::MAX, Some(source));
        let outcome = run(&w).await;
        assert_eq!(outcome.summary.audit, StepStatus::Done);
        assert!(
            matches!(outcome.audit, AuditOutcome::RebuildFailed(_)),
            "{outcome:?}"
        );
        let store = w.runtime.source_store.as_ref().unwrap();
        assert!(store.built.lock().unwrap().is_empty());
        assert_eq!(store.imports.lock().unwrap().len(), 1);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn kit_runtime_refuses_dockerfile_refresh_before_preparation_or_launch() {
    use crate::command::commands::{
        init::{InitCommand, InitCommandFlags},
        ready::{ReadyCommand, ReadyCommandFlags},
        Command,
    };
    let mut w = world("command::project::setup::orchestration_tests::kit_runtime_refuses_dockerfile_refresh_before_preparation_or_launch", 0, usize::MAX);
    let runtime = Arc::new(Runtime {
        caps: Capabilities {
            arbitrary_host_mounts: false,
            kit_declarative: true,
            has_image_store: false,
            image_acquisition: ImageAcquisition::Kit,
            per_launch_vm_settings: false,
            reports_resource_stats: false,
        },
        exit: 0,
        succeed_builds: 0,
        builds: Default::default(),
        launches: Default::default(),
        argv: Default::default(),
        credential_files: Default::default(),
        source_store: None,
        audit_edit: Default::default(),
        terminal: Default::default(),
        cancel_wait: Default::default(),
        cancel_on_start: Default::default(),
        cleanup: Default::default(),
        failure: Default::default(),
    });
    w.engines.runtime = runtime.clone();
    w.engines.agent_engine = Arc::new(crate::engine::agent::AgentEngine::new(
        w.engines.overlay_engine.clone(),
        runtime.clone(),
    ));
    let error = ProjectSetupCommand::new(
        ProjectSetupFlags {
            audit: Some(true),
            ..Default::default()
        },
        w.engines.clone(),
        w.session.clone(),
    )
    .run_with_frontend(&mut Accept::default())
    .await
    .unwrap_err();
    assert!(matches!(
        error,
        CommandError::ProjectRuntimeUnsupported { .. }
    ));
    w.session = Session::open_at_directory_root(
        w.session.git_root().to_path_buf(),
        SessionOpenOptions {
            env: Some(w.session.env().clone()),
            ..Default::default()
        },
    )
    .unwrap();
    let error = ReadyCommand::new(
        ReadyCommandFlags {
            refresh: true,
            agent: Some("claude".into()),
            ..Default::default()
        },
        w.engines.clone(),
        w.session.clone(),
    )
    .with_host_ping(Arc::new(Ping))
    .run_with_frontend(Box::new(Accept::default()))
    .await
    .unwrap_err();
    assert!(error.to_string().contains("Dockerfile refresh"), "{error}");
    let error = InitCommand::new(
        InitCommandFlags {
            agent: "claude".into(),
            aspec: false,
        },
        w.engines.clone(),
        w.session.clone(),
    )
    .run_with_frontend(Box::new(Accept::default()))
    .await
    .unwrap_err();
    assert!(
        error.to_string().contains("Dockerfile initialization"),
        "{error}"
    );
    assert!(runtime.builds.lock().unwrap().is_empty());
    assert!(runtime.launches.lock().unwrap().is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn refresh_receives_sanitized_credentials_and_headless_audits_use_pipes() {
    let mut w = world("command::project::setup::orchestration_tests::refresh_receives_sanitized_credentials_and_headless_audits_use_pipes", 0, usize::MAX);
    ConfigTree::new()
        .global(serde_json::json!({"agents":{"auth":{"refresh":{"enabled":true}}}}))
        .write(&w._s, None);
    let record = ProjectStore::from_env(w.session.env())
        .unwrap()
        .find(w.record.metadata.id)
        .unwrap();
    w.session
        .pin_project(w.session.project().unwrap().clone(), &record)
        .unwrap();
    let overlay = Arc::new(
        crate::engine::overlay::OverlayEngine::with_auth_resolver(
            crate::data::fs::AuthPathResolver::at_home(w._s.home()),
        )
        .with_credential_provider(Arc::new(|_| {
            Some(crate::engine::auth::credential::CredentialFile {
                relative_path: ".credentials.json".into(),
                contents:
                    br#"{"claudeAiOauth":{"accessToken":"test-access","expiresAt":1900000000000}}"#
                        .to_vec(),
                mode: 0o600,
            })
        })),
    );
    w.engines.agent_engine = Arc::new(crate::engine::agent::AgentEngine::new(
        overlay.clone(),
        w.runtime.clone(),
    ));
    w.engines.overlay_engine = overlay;
    let mut frontend = Accept::default();
    let outcome = ProjectSetupCommand::new(
        ProjectSetupFlags {
            audit: Some(true),
            agent: Some("claude".into()),
            ..Default::default()
        },
        w.engines.clone(),
        w.session.clone(),
    )
    .with_headless(HeadlessDefaults::api())
    .run_with_frontend(&mut frontend)
    .await
    .unwrap();
    assert_eq!(outcome.audit, AuditOutcome::Completed);
    assert_eq!(frontend.audits, 1);
    assert!(!w.runtime.terminal.lock().unwrap()[0].interactive);
    assert_eq!(frontend.exits, [0]);
    let files = w.runtime.credential_files.lock().unwrap();
    assert_eq!(
        files.len(),
        1,
        "refresh must resolve credentials, not preview options"
    );
    // Inspect the bytes received at launch. Execution-owned settings are
    // deliberately gone once the audit has completed.
    let (path, contents) = &files[0];
    assert!(contents.contains("test-access"));
    assert!(!contents.contains("refreshToken"));
    assert!(!path.exists());
}

#[tokio::test(flavor = "multi_thread")]
async fn completed_audit_rebuilds_the_project_base_then_every_agent_image() {
    let w = world(
        "command::project::setup::orchestration_tests::completed_audit_rebuilds_the_project_base_then_every_agent_image",
        0,
        usize::MAX,
    );
    let outcome = run(&w).await;
    assert_eq!(
        outcome.audit,
        AuditOutcome::Completed,
        "{:?}",
        outcome.summary
    );
    let root = w.session.setup_root();
    let base = crate::data::image_tags::setup_project_image_tag(&root);
    let agent = |a| crate::data::image_tags::setup_agent_image_tag(&root, a);
    assert_eq!(
        references(&w),
        [
            base.clone(),
            agent("claude"),
            base,
            agent("claude"),
            agent("codex")
        ],
        "bootstrap base+agent, then the post-audit base and every agent"
    );
    let launches = w.runtime.launches.lock().unwrap();
    assert_eq!(launches.len(), 1);
    let prompt = launches[0].as_deref().unwrap();
    assert!(prompt.contains("/workspace/repos/api") && prompt.contains("/workspace/repos/web"));
    assert!(prompt.contains("/awman/project/Dockerfile.dev"));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_failing_agent_is_an_audit_failure_and_nothing_is_rebuilt() {
    let w = world(
        "command::project::setup::orchestration_tests::a_failing_agent_is_an_audit_failure_and_nothing_is_rebuilt",
        3,
        usize::MAX,
    );
    let outcome = run(&w).await;
    assert_eq!(
        outcome.audit,
        AuditOutcome::AuditFailed("exited with code 3".into())
    );
    assert_eq!(references(&w).len(), 2, "only the bootstrap images");
    assert!(matches!(outcome.summary.image_rebuild, StepStatus::Skipped));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_failed_post_audit_rebuild_is_reported_apart_from_the_audit() {
    let w = world(
        "command::project::setup::orchestration_tests::a_failed_post_audit_rebuild_is_reported_apart_from_the_audit",
        0,
        2,
    );
    let outcome = run(&w).await;
    let AuditOutcome::RebuildFailed(reason) = &outcome.audit else {
        panic!("{:?}", outcome.audit)
    };
    assert!(reason.contains("toolchain unavailable"), "{reason}");
    assert_eq!(outcome.summary.audit, StepStatus::Done);
    assert!(w.store_ok());
}

impl World {
    fn store_ok(&self) -> bool {
        ProjectStore::from_env(self.session.env())
            .unwrap()
            .find(self.record.metadata.id)
            .is_ok()
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn project_refresh_builds_in_the_selected_store_and_imports_before_the_audit() {
    use crate::data::config::image_source::ImageSourceSpec;
    let sources = [
        ImageSourceSpec::AppleStore { reference: None },
        #[cfg(unix)]
        ImageSourceSpec::DockerStore {
            host: Some("unix:///tmp/project-refresh-test.sock".into()),
            tls: None,
            reference: None,
        },
    ];
    for source in sources {
        let w = world_with_source(
            "command::project::setup::orchestration_tests::project_refresh_builds_in_the_selected_store_and_imports_before_the_audit",
            0, usize::MAX, Some((source.clone(), true)),
        );
        std::fs::write(
            w.record.dir.join(".awman/Dockerfile.unknown"),
            "FROM scratch\n",
        )
        .unwrap();
        let outcome = run(&w).await;
        assert_eq!(
            outcome.audit,
            AuditOutcome::Completed,
            "{:?}",
            outcome.summary
        );
        let store = w.runtime.source_store.as_ref().unwrap();
        let setup = w.session.setup_root();
        let base = crate::data::image_tags::setup_project_image_tag(&setup);
        let claude = crate::data::image_tags::setup_agent_image_tag(&setup, "claude");
        let codex = crate::data::image_tags::setup_agent_image_tag(&setup, "codex");
        assert_eq!(
            *store.built.lock().unwrap(),
            [
                base.clone(),
                claude.clone(),
                base,
                claude.clone(),
                codex.clone()
            ]
        );
        assert_eq!(
            *store.imports.lock().unwrap(),
            [claude.clone(), claude, codex]
        );
        for request in store.import_requests.lock().unwrap().iter() {
            assert_eq!(request.source.kind(), source.kind());
            assert!(request.expected_built_identity.is_some());
            assert!(request.refresh);
        }
        for request in store.source_build_requests.lock().unwrap().iter() {
            assert_eq!(request.context, w.record.dir);
            let expected = match &source {
                ImageSourceSpec::AppleStore { .. } => crate::engine::container::BuildTarget::Apple,
                ImageSourceSpec::DockerStore { host, .. } => {
                    crate::engine::container::BuildTarget::Docker {
                        endpoint: host.clone().unwrap(),
                    }
                }
                _ => unreachable!(),
            };
            assert_eq!(request.target, expected);
        }
        assert!(store.source_build_recipes.lock().unwrap()[2]
            .1
            .contains("RUN echo refreshed"));
        let launches = w.runtime.launches.lock().unwrap();
        assert_eq!(launches.len(), 1);
        let prompt = launches[0].as_deref().unwrap();
        assert!(prompt.contains("/workspace/repos/api") && prompt.contains("/workspace/repos/web"));
        assert!(prompt.contains("/awman/project/Dockerfile.dev"));
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn failed_bootstrap_import_does_not_launch_the_audit_with_an_old_image() {
    let w = world_with_source(
        "command::project::setup::orchestration_tests::failed_bootstrap_import_does_not_launch_the_audit_with_an_old_image",
        0, usize::MAX,
        Some((crate::data::config::image_source::ImageSourceSpec::AppleStore { reference: None }, true)),
    );
    let store = w.runtime.source_store.as_ref().unwrap();
    let tag = crate::data::image_tags::setup_agent_image_tag(&w.session.setup_root(), "claude");
    store.installed.lock().unwrap().insert(
        tag.clone(),
        crate::engine::image_prep::contracts::identity(&tag),
    );
    store
        .apple_missing
        .store(true, std::sync::atomic::Ordering::SeqCst);
    let outcome = run(&w).await;
    assert!(
        matches!(outcome.audit, AuditOutcome::LaunchFailed(_)),
        "{:?}",
        outcome.audit
    );
    assert_eq!(outcome.summary.image_build, StepStatus::Done);
    assert!(matches!(
        outcome.summary.agent_image_build,
        StepStatus::Failed(_)
    ));
    assert!(w.runtime.launches.lock().unwrap().is_empty());
    assert_eq!(store.built.lock().unwrap().len(), 2);
    assert!(w.store_ok());
}

#[tokio::test(flavor = "multi_thread")]
async fn failed_source_rebuild_is_reported_after_a_successful_audit() {
    let w = world_with_source(
        "command::project::setup::orchestration_tests::failed_source_rebuild_is_reported_after_a_successful_audit",
        0, 2,
        Some((crate::data::config::image_source::ImageSourceSpec::AppleStore { reference: None }, true)),
    );
    let outcome = run(&w).await;
    assert!(
        matches!(outcome.audit, AuditOutcome::RebuildFailed(_)),
        "{:?}",
        outcome.audit
    );
    assert_eq!(outcome.summary.audit, StepStatus::Done);
    assert!(matches!(
        outcome.summary.image_rebuild,
        StepStatus::Failed(_)
    ));
    assert_eq!(
        w.runtime
            .source_store
            .as_ref()
            .unwrap()
            .imports
            .lock()
            .unwrap()
            .len(),
        1
    );
    assert!(w.store_ok());
}

#[tokio::test(flavor = "multi_thread")]
async fn project_build_without_audit_honors_the_builder_setting() {
    for enabled in [true, false] {
        let w = world_with_source(
            "command::project::setup::orchestration_tests::project_build_without_audit_honors_the_builder_setting",
            0, usize::MAX,
            Some((crate::data::config::image_source::ImageSourceSpec::AppleStore { reference: None }, enabled)),
        );
        let outcome = run_flags(
            &w,
            ProjectSetupFlags {
                audit: Some(false),
                build: true,
                agent: Some("claude".into()),
            },
        )
        .await;
        assert_eq!(outcome.audit, AuditOutcome::Declined);
        assert_eq!(
            outcome.summary.agent_image_build,
            StepStatus::Done,
            "{:?}",
            outcome.summary
        );
        assert!(w.runtime.launches.lock().unwrap().is_empty());
        let store = w.runtime.source_store.as_ref().unwrap();
        assert_eq!(store.imports.lock().unwrap().len(), 2);
        assert_eq!(
            store.built.lock().unwrap().len(),
            if enabled { 3 } else { 0 }
        );
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn project_build_without_audit_reports_every_failed_agent_image() {
    let w = world(
        "command::project::setup::orchestration_tests::project_build_without_audit_reports_every_failed_agent_image",
        0,
        1,
    );
    let outcome = run_flags(
        &w,
        ProjectSetupFlags {
            audit: Some(false),
            build: true,
            agent: Some("codex".into()),
        },
    )
    .await;
    assert_eq!(outcome.summary.image_build, StepStatus::Done);
    let StepStatus::Failed(reason) = &outcome.summary.agent_image_build else {
        panic!("{:?}", outcome.summary)
    };
    // The selected agent builds first; a later failure never hides it.
    assert!(
        reason.starts_with("codex: ") && reason.contains("; claude: "),
        "{reason}"
    );
    let root = w.session.setup_root();
    assert_eq!(
        references(&w),
        [
            crate::data::image_tags::setup_project_image_tag(&root),
            crate::data::image_tags::setup_agent_image_tag(&root, "codex"),
            crate::data::image_tags::setup_agent_image_tag(&root, "claude"),
        ]
    );
}
