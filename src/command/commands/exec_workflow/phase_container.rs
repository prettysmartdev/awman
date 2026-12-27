//! Interactive setup/teardown containers.
//!
//! A setup/teardown shell step normally runs headless: its command is
//! `exec`'d into a background container with no PTY and each output line is
//! streamed through `on_phase_step_output`. When the run has interactive
//! terminals, an uncredentialed step runs
//! in a foreground container the frontend's PTY attaches to, exactly like an
//! agent step. The container's shape, and the transcript it keeps, are the
//! runtime's ([`ContainerRuntime::build_phase_step`]); this module only wires
//! the command's frontend to it and reports the result to the workflow engine.
//! A step holding a secret env grant (a token) always uses the filtered
//! background stream, so raw terminal output cannot expose it before the
//! engine redacts it. A transport-only grant (an SSH key, the isolated git
//! metadata) has nothing to redact and keeps the foreground PTY.
//!
//! The headless path's contract is kept: the full transcript comes back as
//! the step's [`ExecOutput`], so a failing step's `on_failure` agent still gets
//! the output in its failure file. A PTY merges the command's stdout and
//! stderr into one stream, so the transcript is returned as `stdout` and
//! `stderr` is left empty.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use super::SharedWorkflowFrontend;
use crate::command::project::worktree_guard::LaunchMarker;
use crate::data::launch_metadata::LaunchFacts;
use crate::engine::agent_runtime::background::{AgentExec, ExecOutput};
use crate::engine::agent_runtime::execution::AgentInstance;
use crate::engine::agent_runtime::AgentRuntimeEngine as _;
use crate::engine::container::options::OverlaySpec;
use crate::engine::container::{ContainerRuntime, PhaseStepContainerSpec};
use crate::engine::error::EngineError;
use crate::engine::workflow::PhaseStepRef;

/// How long to wait, after the container exits, for the runtime to finish
/// reading the last of its output into the transcript. Reading normally
/// ends at the process's EOF; this only bounds a reader that never does.
const TRANSCRIPT_FLUSH_TIMEOUT: Duration = Duration::from_secs(2);

/// One setup/teardown entry's repository scope: `repo` (working directory)
/// and `repos` (mounted set), copied from the workflow definition.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct PhaseRepoScope {
    pub repo: Option<String>,
    pub repos: Option<Vec<String>>,
}

impl PhaseRepoScope {
    /// The scopes of a phase's entries, by entry index.
    pub(crate) fn setup(workflow: &crate::data::workflow_definition::Workflow) -> Vec<Self> {
        workflow
            .setup
            .iter()
            .map(|e| Self {
                repo: e.repo.clone(),
                repos: e.repos.clone(),
            })
            .collect()
    }
    pub(crate) fn teardown(workflow: &crate::data::workflow_definition::Workflow) -> Vec<Self> {
        workflow
            .teardown
            .iter()
            .map(|e| Self {
                repo: e.repo.clone(),
                repos: e.repos.clone(),
            })
            .collect()
    }
}

/// A named-project phase container's workspace: the invocation's one plan,
/// narrowed per entry by the same selection agent steps use
/// (`ResolvedProjectWorkspace::step_view`): `repo` chooses the working
/// directory and `repos` the mounted repositories.
#[derive(Clone, Copy)]
pub(crate) struct PhaseProject<'a> {
    pub plan: &'a Arc<crate::data::project::ResolvedProjectWorkspace>,
    /// One scope per entry of this phase, by entry index.
    pub scopes: &'a [PhaseRepoScope],
    /// Narrow every project mount to read-only for this container.
    pub read_only: bool,
}

/// Agent label used for the plan view of a setup/teardown container. Phase
/// containers run shell steps, never an agent, so no agent Dockerfile applies.
const PHASE_VIEW_AGENT: &str = "phase";

impl PhaseProject<'_> {
    /// The per-container launch view for entry `index`.
    pub(crate) fn view(
        &self,
        index: usize,
    ) -> Result<crate::data::project::ProjectLaunchView, EngineError> {
        let access = if self.read_only {
            crate::data::workspace::WorkspaceAccess::ReadOnly
        } else {
            self.plan.access()
        };
        let scope = self.scopes.get(index).cloned().unwrap_or_default();
        let (plan, cwd) = self
            .plan
            .step_view(scope.repo.as_deref(), scope.repos.as_deref(), access)
            .map_err(|e| EngineError::Config(format!("setup/teardown step: {e}")))?;
        let cwd = cwd.unwrap_or_else(|| plan.primary_cwd().to_path_buf());
        let view = crate::data::project::ProjectLaunchView::new(
            Arc::new(plan),
            PHASE_VIEW_AGENT,
            &cwd,
            access,
        )
        .map_err(|e| EngineError::Config(e.to_string()))?;
        view.verify_sources()
            .map_err(|e| EngineError::Config(e.to_string()))?;
        Ok(view)
    }
}

pub(crate) struct PhaseContainerWorkspace {
    pub workspace_exclusions: Vec<crate::data::workspace::WorkspaceExclusionPlan>,
    pub private_git: Option<Arc<crate::engine::git::remote_push::RemotePushGit>>,
    pub workdir: PathBuf,
    pub host_env: crate::data::config::env::EnvSnapshot,
    pub env: HashMap<String, String>,
    /// awman's grant settings, delivered as container literals.
    pub literal_env: HashMap<String, String>,
    pub overlays: Vec<OverlaySpec>,
    pub builtin_launch: Option<crate::data::config::builtin_launch::BuiltinLaunchSettings>,
    pub host_access: bool,
}

/// The setup and teardown factories share this launch boundary. Resolve the
/// session policy before choosing whether the step owns a foreground PTY.
pub(crate) struct PhaseContainerFactory<'a> {
    /// The engine that the command launches through, which names its
    /// containers and says whether it may still start one.
    pub engine: &'a dyn crate::engine::agent_runtime::AgentRuntimeEngine,
    pub runtime: &'a Arc<ContainerRuntime>,
    pub frontend: &'a SharedWorkflowFrontend,
    pub agent_engine: &'a crate::engine::agent::AgentEngine,
    pub session: &'a crate::data::session::Session,
    pub image: &'a str,
    pub workdir: &'a std::path::Path,
    pub interactive: bool,
    pub secret_env: &'a [(String, crate::engine::auth::credential::SecretString)],
    pub git_cache_seed: Option<&'a crate::data::secret::SecretString>,
    pub transport: Option<&'a Arc<crate::engine::git::remote_push::RemotePushGit>>,
    /// Named projects: mount the invocation plan instead of `workdir`.
    pub project: Option<PhaseProject<'a>>,
    /// Set once a container of this run owns the checkouts.
    pub launched: &'a LaunchMarker,
}
impl PhaseContainerFactory<'_> {
    pub fn build(
        &self,
        step: &PhaseStepRef,
        env: &super::prepare::PhaseEnvironment,
        overlays: &[OverlaySpec],
    ) -> Result<Box<dyn AgentExec>, EngineError> {
        self.engine.may_launch()?;
        let launch = self.agent_engine.builtin_launch_settings(self.session)?;
        let host_access = self.agent_engine.host_access_requested(self.session)?;
        let mut view = self
            .project
            .as_ref()
            .map(|project| project.view(step.index))
            .transpose()?;
        let workdir = view
            .as_ref()
            .map_or(self.workdir, |view| view.cwd())
            .to_path_buf();
        let mounts = view.as_ref().map_or_else(
            || {
                vec![
                    crate::data::workspace::WorkspaceExclusionMount::default_mount(
                        &workdir,
                        if cfg!(windows) {
                            Path::new(crate::data::workspace::WORKSPACE_GUEST_PATH)
                        } else {
                            &workdir
                        },
                        crate::data::workspace::WorkspaceAccess::ReadWrite,
                    ),
                ]
            },
            |view| view.exclusion_mounts(),
        );
        let declarations = env
            .exclusion_launch
            .as_ref()
            .map_or(&[][..], |inputs| inputs.collected.declarations.as_slice());
        let resolution =
            self.agent_engine
                .resolve_workspace_exclusions(self.session, &mounts, declarations)?;
        resolution.report_warnings(&mut **self.frontend.lock().unwrap());
        self.agent_engine
            .require_workspace_exclusions(&resolution)?;
        let mut resolved_overlays = Vec::new();
        if let Some(inputs) = &env.exclusion_launch {
            let mut directories = inputs.collected.directories.clone();
            resolution.retain_surviving(
                &mut directories,
                self.agent_engine
                    .workspace_exclusion_session(self.session)
                    .working_dir(),
            );
            for directory in &mut directories {
                directory.host = crate::data::fs::OverlayPathResolver::make_absolute_with_cwd(
                    &directory.host,
                    self.agent_engine
                        .workspace_exclusion_session(self.session)
                        .working_dir(),
                )
                .to_string_lossy()
                .into_owned();
            }
            resolved_overlays = self.agent_engine.overlay_engine().build_scoped_overlays(
                self.session,
                crate::engine::overlay::PhaseOverlayRequest {
                    directories,
                    ssh_directories: inputs.collected.ssh_directories.clone(),
                    container_home: self.runtime.image_home_dir(self.image)?,
                },
                None,
                &inputs.command_mounts,
            )?;
        }
        resolved_overlays.extend_from_slice(overlays);
        let overlays = resolved_overlays.as_slice();
        view = view
            .map(|v| v.with_workspace_exclusions(resolution.plans().to_vec()))
            .transpose()
            .map_err(|e| EngineError::Config(e.to_string()))?;
        let mut secret_env = self.secret_env.to_vec();
        // Caller overrides come last, including names also supplied by grants.
        secret_env.extend(env.secret_env.iter().cloned());
        let container: Box<dyn AgentExec> =
            if self.interactive && secret_env.is_empty() && self.git_cache_seed.is_none() {
                Box::new(
                    InteractivePhaseContainer::new(
                        self.runtime.clone(),
                        self.frontend.clone(),
                        step,
                        self.image,
                        PhaseContainerWorkspace {
                            workspace_exclusions: resolution.plans().to_vec(),
                            private_git: self.transport.cloned(),
                            workdir: workdir.to_path_buf(),
                            host_env: self.session.env().clone(),
                            env: env.env.clone(),
                            literal_env: env.literal_env.clone(),
                            overlays: overlays.to_vec(),
                            builtin_launch: launch,
                            host_access,
                        },
                    )
                    .with_project(view.clone())
                    .with_launch_marker(self.launched.clone()),
                )
            } else {
                // A streamed step opens its window at its first output line,
                // under this title and runtime.
                self.frontend.lock().unwrap().report_launch(
                    LaunchFacts::phase_step(step.kind, &step.description)
                        .on_runtime(self.runtime.runtime_kind()),
                );
                let name = self.engine.container_name_prefix().map(|prefix| {
                    format!(
                        "{prefix}{}{}",
                        crate::command::commands::api_server::owned_runtime::PHASE,
                        uuid::Uuid::new_v4().simple()
                    )
                });
                let request = crate::engine::container::background::BackgroundLaunchRequest {
                    private_git: self.transport,
                    labels: &[],
                    secret_env: &secret_env,
                    name: name.as_deref(),
                    image: self.image,
                    workdir: &workdir,
                    env,
                    literal_env: &env.literal_env,
                    overlays,
                    builtin_launch: launch.as_ref(),
                    host_access,
                };
                let background = match &view {
                    None => self
                        .runtime
                        .launch_background_with_exclusions(&request, resolution.plans())?,
                    Some(view) => self.runtime.start_project_background(
                        &request,
                        &crate::engine::container::phase_step::ProjectPhaseSpec {
                            view,
                            image: self.image,
                            overlays,
                            env,
                            builtin_launch: launch.as_ref(),
                        },
                    )?,
                };
                self.launched.mark();
                if let Some(seed) = self.git_cache_seed {
                    background.seed_git_credentials(seed)?;
                }
                Box::new(background)
            };
        // A per-exec step `env` reaches a background container as
        // `exec -e KEY=VALUE`, which would replace the container's own value;
        // awman's grant settings must keep theirs.
        let container: Box<dyn AgentExec> = if env.literal_env.is_empty() {
            container
        } else {
            Box::new(GrantLiteralGuard {
                inner: container,
                reserved: env.literal_env.keys().cloned().collect(),
            })
        };
        if let Some(transport) = self.transport {
            Ok(Box::new(TransportPhaseContainer {
                inner: container,
                transport: transport.clone(),
                setup: step.kind == crate::data::workflow_state::PhaseKind::Setup,
            }))
        } else {
            Ok(container)
        }
    }
}

/// Drops a step's own `env` entries that name one of awman's grant
/// settings, so a workflow file cannot replace `GIT_CONFIG_GLOBAL`,
/// `GIT_DIR` or the other values that isolate the step's Git transport.
struct GrantLiteralGuard {
    inner: Box<dyn AgentExec>,
    reserved: std::collections::HashSet<String>,
}
impl GrantLiteralGuard {
    fn step_env(&self, env: Option<&HashMap<String, String>>) -> Option<HashMap<String, String>> {
        env.map(|env| {
            env.iter()
                .filter(|(key, _)| !self.reserved.contains(*key))
                .map(|(key, value)| (key.clone(), value.clone()))
                .collect()
        })
    }
}
impl AgentExec for GrantLiteralGuard {
    fn failure_transcript(&self) -> Option<PathBuf> {
        self.inner.failure_transcript()
    }
    fn exec(
        &self,
        command: &str,
        env: Option<&HashMap<String, String>>,
    ) -> Result<ExecOutput, EngineError> {
        self.inner.exec(command, self.step_env(env).as_ref())
    }
    fn exec_streaming(
        &self,
        command: &str,
        env: Option<&HashMap<String, String>>,
        on_line: &mut dyn FnMut(&str),
    ) -> Result<ExecOutput, EngineError> {
        self.inner
            .exec_streaming(command, self.step_env(env).as_ref(), on_line)
    }
}

struct TransportPhaseContainer {
    inner: Box<dyn AgentExec>,
    transport: Arc<crate::engine::git::remote_push::RemotePushGit>,
    setup: bool,
}
impl AgentExec for TransportPhaseContainer {
    fn failure_transcript(&self) -> Option<PathBuf> {
        self.inner.failure_transcript()
    }
    fn exec(
        &self,
        command: &str,
        env: Option<&HashMap<String, String>>,
    ) -> Result<ExecOutput, EngineError> {
        self.exec_streaming(command, env, &mut |_| {})
    }
    fn exec_streaming(
        &self,
        command: &str,
        env: Option<&HashMap<String, String>>,
        on_line: &mut dyn FnMut(&str),
    ) -> Result<ExecOutput, EngineError> {
        // Records the live HEAD/index identity the step's publication must
        // still find before it may replace them.
        self.transport.refresh_workflow_metadata()?;
        let result = self.inner.exec_streaming(command, env, on_line);
        if self.setup {
            // Publication is Git-lock-coordinated and refuses to overwrite
            // staging done while the step ran; the live files then keep their
            // previous complete content.
            if let Err(error) = self.transport.sync_workflow_metadata() {
                let message =
                    format!("setup step Git changes were not published to the repository: {error}");
                on_line(&message);
                // Ordinary command failures are Ok(ExecOutput) with a
                // nonzero exit code. Preserve their transcript and exit code
                // for workflow recovery, just like runtime/launch errors.
                let output = result?;
                if output.exit_code != 0 {
                    return Ok(output);
                }
                return Err(EngineError::Git(message));
            }
        }
        result
    }
}

/// One setup/teardown step's container, not yet started. The engine asks the
/// phase's container factory for one of these per step, then calls
/// [`AgentExec::exec_streaming`] with the step's command, which launches the
/// container, blocks until it exits, and returns its transcript.
///
/// Carries the same image, workspace mount, overlays and `env()` passthrough
/// the headless path hands `ContainerRuntime::start_background`.
pub(crate) struct InteractivePhaseContainer {
    runtime: Arc<ContainerRuntime>,
    frontend: SharedWorkflowFrontend,
    step: PhaseStepRef,
    image: String,
    workspace: PhaseContainerWorkspace,
    /// The named-project view; when set `workspace.workdir` is its guest cwd.
    project: Option<crate::data::project::ProjectLaunchView>,
    failure_transcript: std::sync::Mutex<Option<PathBuf>>,
    launched: LaunchMarker,
}

impl InteractivePhaseContainer {
    pub(crate) fn new(
        runtime: Arc<ContainerRuntime>,
        frontend: SharedWorkflowFrontend,
        step: &PhaseStepRef,
        image: &str,
        workspace: PhaseContainerWorkspace,
    ) -> Self {
        Self {
            runtime,
            frontend,
            step: step.clone(),
            image: image.to_string(),
            workspace,
            project: None,
            failure_transcript: Default::default(),
            launched: Default::default(),
        }
    }

    /// Mark `launched` once this step's container has started.
    pub(crate) fn with_launch_marker(mut self, launched: LaunchMarker) -> Self {
        self.launched = launched;
        self
    }

    /// Mount the invocation's project plan instead of the single workspace.
    pub(crate) fn with_project(
        mut self,
        view: Option<crate::data::project::ProjectLaunchView>,
    ) -> Self {
        self.project = view;
        self
    }

    fn run(
        &self,
        command: &str,
        step_env: Option<&HashMap<String, String>>,
    ) -> Result<ExecOutput, EngineError> {
        let spec = PhaseStepContainerSpec {
            private_git: self.workspace.private_git.as_ref(),
            builtin_launch: self.workspace.builtin_launch.as_ref(),
            host_access: self.workspace.host_access,
            image: &self.image,
            workdir: &self.workspace.workdir,
            overlays: &self.workspace.overlays,
            env: &self.workspace.env,
            literal_env: &self.workspace.literal_env,
            command,
            step_env,
        };
        let instance = match &self.project {
            None => {
                let mut options = spec.protected_options(&self.workspace.host_env)?;
                if !self.workspace.workspace_exclusions.is_empty() {
                    options.push(
                        crate::engine::container::options::ContainerOption::WorkspaceExclusions(
                            self.workspace.workspace_exclusions.clone(),
                        ),
                    );
                }
                let options =
                    crate::engine::container::options::ResolvedContainerOptions::resolve_in(
                        options,
                        &self.workspace.host_env,
                    )?;
                self.runtime.build(options)?
            }
            Some(view) => self.runtime.build_project_phase_step_in(
                &spec,
                &crate::engine::container::phase_step::ProjectPhaseSpec {
                    view,
                    image: &self.image,
                    overlays: &self.workspace.overlays,
                    env: &self.workspace.env,
                    builtin_launch: self.workspace.builtin_launch.as_ref(),
                },
                &self.workspace.host_env,
            )?,
        };
        self.run_instance(instance)
    }

    pub(crate) fn run_instance(
        &self,
        instance: Box<dyn AgentInstance>,
    ) -> Result<ExecOutput, EngineError> {
        *self.failure_transcript.lock().unwrap() = None;
        let redaction = instance.output_redaction();
        redaction.absorb(&self.frontend.lock().unwrap().output_redaction());
        // The step's window: its title and the backend it runs on. No agent
        // runs, so none is named.
        self.frontend.lock().unwrap().report_launch(
            LaunchFacts::phase_step(self.step.kind, &self.step.description)
                .on_runtime(self.runtime.runtime_kind()),
        );

        let mut execution =
            match instance.run_with_frontend(self.frontend.clone().into_agent_frontend()) {
                Ok(e) => e,
                Err(e) => {
                    // `take_io` may already have put the terminal in raw mode (CLI)
                    // or readied a container window (TUI); hand it back.
                    self.report_exited(-1);
                    return Err(e);
                }
            };
        self.launched.mark();
        let transcript = execution.output_tail();

        let exit = tokio::runtime::Handle::current().block_on(execution.wait());
        drop(execution);
        self.report_exited(exit.as_ref().map(|e| e.exit_code).unwrap_or(-1));
        let exit = exit?;

        let stdout = match transcript {
            Some(tail) => {
                tail.wait_for_writers(TRANSCRIPT_FLUSH_TIMEOUT);
                if exit.exit_code != 0 {
                    let saved = (|| -> Result<PathBuf, EngineError> {
                        let mut reader = crate::engine::auth::redaction::RedactedReader::new(
                            tail.transcript_reader().map_err(|e| {
                                EngineError::Other(format!("read phase transcript: {e}"))
                            })?,
                            redaction.clone(),
                        );
                        let paths =
                            crate::data::fs::WorkflowLogPaths::from_env(&self.workspace.host_env)?;
                        Ok(paths.write_container_log_from_reader(
                            uuid::Uuid::new_v4(),
                            &self.step.description,
                            "phase",
                            &mut reader,
                        )?)
                    })();
                    let excerpt = redaction.redact(&tail.plain_text());
                    match saved {
                        Ok(path) => {
                            *self.failure_transcript.lock().unwrap() = Some(path.clone());
                            format!(
                                "{excerpt}\n[awman: full transcript saved to {}]\n",
                                path.display()
                            )
                        }
                        Err(error) => {
                            self.frontend.lock().unwrap().write_message(
                                crate::data::message::UserMessage {
                                    level: crate::data::message::MessageLevel::Warning,
                                    text: format!(
                                        "could not retain the full phase transcript: {error}"
                                    ),
                                },
                            );
                            format!("[awman: full transcript could not be saved: {error}; bounded excerpt follows]\n{excerpt}")
                        }
                    }
                } else {
                    tail.plain_text()
                }
            }
            None => String::new(),
        };
        Ok(ExecOutput {
            stdout,
            stderr: String::new(),
            exit_code: exit.exit_code,
        })
    }

    fn report_exited(&self, exit_code: i32) {
        self.frontend
            .lock()
            .unwrap()
            .report_phase_step_container_exited(self.step.kind, exit_code);
    }
}

impl AgentExec for InteractivePhaseContainer {
    fn failure_transcript(&self) -> Option<PathBuf> {
        self.failure_transcript.lock().unwrap().clone()
    }
    fn exec(
        &self,
        command: &str,
        env: Option<&HashMap<String, String>>,
    ) -> Result<ExecOutput, EngineError> {
        self.run(command, env)
    }

    /// The output is on the user's screen already, in the PTY, so nothing is
    /// streamed line by line — `on_line` would only print it a second time.
    fn exec_streaming(
        &self,
        command: &str,
        env: Option<&HashMap<String, String>>,
        _on_line: &mut dyn FnMut(&str),
    ) -> Result<ExecOutput, EngineError> {
        self.run(command, env)
    }
}

#[cfg(test)]
mod publication_tests {
    use super::*;
    use awman_test_support::capability::LocalGit;
    use awman_test_support::fixtures::RepoBuilder;
    use awman_test_support::{TestCase, TestSandbox};

    struct SetupExit {
        index: PathBuf,
        lock: PathBuf,
        staged: Vec<u8>,
        exit_code: i32,
    }

    impl AgentExec for SetupExit {
        fn exec(
            &self,
            _: &str,
            _: Option<&HashMap<String, String>>,
        ) -> Result<ExecOutput, EngineError> {
            std::fs::write(&self.index, &self.staged).unwrap();
            std::fs::write(&self.lock, "another Git writer").unwrap();
            Ok(ExecOutput {
                stdout: "full setup output".into(),
                stderr: "setup diagnostic".into(),
                exit_code: self.exit_code,
            })
        }
    }

    #[test]
    fn publication_conflict_preserves_a_failed_setup_exit_and_transcript() {
        let s = TestSandbox::for_test(TestCase::component("command::commands::exec_workflow::phase_container::publication_tests::publication_conflict_preserves_a_failed_setup_exit_and_transcript"));
        s.require::<LocalGit>();
        #[cfg(windows)]
        {
            // Inline lib tests have their own provider statics, distinct from
            // the awman dependency linked by the native shim dev-dependency.
            crate::data::fs::git_metadata::GitMetadataCopy::install_windows_publisher(
                awman_host_shims::publish_git_metadata,
            );
            crate::engine::git::transport::install_windows_spawn(awman_host_shims::spawn_git);
        }
        let repo = RepoBuilder::new(&s, "repo").file("a.txt", "a").init();
        let env = crate::data::config::env::EnvSnapshot::from_full_env(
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
        let git = crate::engine::git::GitEngine::with_env(env);
        let source = git.capture_workflow_git_source(repo.path()).unwrap();
        let staged_path = s.work().join("staged-index");
        std::fs::copy(repo.path().join(".git/index"), &staged_path).unwrap();
        repo.write("setup.txt", "setup");
        s.command("git")
            .args(["add", "setup.txt"])
            .current_dir(repo.path())
            .env("GIT_INDEX_FILE", &staged_path)
            .label("git add (setup fixture)")
            .run()
            .assert_success();
        let original = std::fs::read(repo.path().join(".git/index")).unwrap();
        for exit_code in [17, 0] {
            let transport = Arc::new(
                git.isolate_workflow_transport(&source, "https://approved.test/o/r")
                    .unwrap(),
            );
            let lock = repo.path().join(".git/index.lock");
            let container = TransportPhaseContainer {
                inner: Box::new(SetupExit {
                    index: transport.metadata_dir().join("index"),
                    lock: lock.clone(),
                    staged: std::fs::read(&staged_path).unwrap(),
                    exit_code,
                }),
                transport,
                setup: true,
            };
            let mut transcript = Vec::new();
            let result = container
                .exec_streaming("setup", None, &mut |line| transcript.push(line.to_string()));
            assert!(
                transcript
                    .iter()
                    .any(|line| line.contains("Git changes were not published")
                        && line.contains("index.lock")),
                "{transcript:?}"
            );
            if exit_code == 0 {
                assert!(result.unwrap_err().to_string().contains("index.lock"));
            } else {
                let output = result.unwrap();
                assert_eq!(output.exit_code, 17);
                assert_eq!(output.stdout, "full setup output");
                assert_eq!(output.stderr, "setup diagnostic");
            }
            assert_eq!(
                std::fs::read(repo.path().join(".git/index")).unwrap(),
                original
            );
            assert_eq!(std::fs::read(&lock).unwrap(), b"another Git writer");
            std::fs::remove_file(lock).unwrap();
        }
    }
}
