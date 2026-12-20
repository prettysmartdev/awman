//! `engine::agent` — `AgentEngine`. Cross-cutting agent concerns called by
//! `chat`, `exec`, and `ready`.
//!
//! Every agent is described by one `AgentDefinition` (`definition.rs`),
//! resolved through `AgentRegistry` (`registry.rs`). All first-party
//! agent-name branching lives in `first_party.rs`; any other agent is a
//! custom definition. Option builders resolve once and pass the definition
//! down.

use std::{path::Path, sync::Arc};

use crate::data::config::agents::LaunchMode;
use crate::data::config::builtin_launch::BuiltinLaunchSettings;
use crate::data::session::{AgentName, Session};
use crate::data::setup_step::{AgentSetupStep, SetupStep};
use crate::data::step_status::StepStatus;
use crate::data::workspace::{WorkspaceAccess, WorkspaceMountSpec};
use crate::engine::agent_runtime::{AgentRuntimeEngine, ResolvedAgentOptions};
use crate::engine::auth::{AgentCredentials, CredentialDelivery, RefreshableCredentialDelivery};
use crate::engine::container::options::{
    ContainerOption, EnvLiteral, EnvVar, ImageRef, PlanMode, YoloMode,
};
use crate::engine::error::EngineError;
use crate::engine::overlay::{ContextOverlay, DirectorySpec, OverlayEngine, OverlayRequest};
use crate::engine::sandbox::options::SandboxOption;
use crate::engine::worker::lease_workspace::{read_only_unsupported, validate_workspace_mounts};

pub mod audit;
pub mod automation;
pub mod custom;
pub mod definition;
pub mod download;
mod exclusions;
pub mod first_party;
pub mod frontend;
pub mod host_settings;
pub mod image_freshness;
pub mod opencode_plan_guard;
pub mod profile_state;
pub mod registry;
pub mod sbx_contract;
mod seeded_prompt;
pub mod session_seed;
mod workspace_trust;

pub use definition::*;
pub use frontend::{AgentImageFrontend, AuditSession};
pub use registry::{AgentRegistry, ResolvedAgent};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DockerfileSync {
    Unchanged,
    Written,
    UserOwned,
}

/// Reviewable result of comparing the file on disk with the approved recipe.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DockerfilePreview {
    pub action: DockerfileSync,
    pub previous_hash: Option<String>,
    pub differs_from_render: bool,
    pub warnings: Vec<String>,
    rendered: Option<String>,
    /// The recipe on disk when the preview was taken, read once through the
    /// root's [`image_freshness::RecipeReader`].
    existing: Option<Vec<u8>>,
}

impl PartialEq<DockerfileSync> for DockerfilePreview {
    fn eq(&self, other: &DockerfileSync) -> bool {
        self.action == *other
    }
}

impl DockerfilePreview {
    pub fn definition_changed(&self) -> bool {
        self.action == DockerfileSync::Written && self.previous_hash.is_some()
    }

    /// Bytes provisioning would leave on disk, without writing or
    /// downloading: the render, or the recipe the preview read. A missing
    /// download recipe remains unknown until preparation runs.
    pub fn effective_bytes(&self) -> Option<Vec<u8>> {
        if self.action == DockerfileSync::Written {
            return self.rendered.as_ref().map(|text| text.as_bytes().to_vec());
        }
        self.existing.clone()
    }
}

/// Inspect without writing, so approval UIs can describe the Dockerfile
/// actually used. The recipe is read through `recipes`, the one reader its
/// hash and build use (confined for agent-writable setup). File I/O: call
/// it on the blocking pool.
pub fn preview_agent_dockerfile(
    def: &ResolvedAgent,
    recipes: &image_freshness::RecipeReader,
    project_tag: &str,
) -> Result<DockerfilePreview, EngineError> {
    let path = recipes.paths().agent_dockerfile(&def.name);
    let existing_bytes = recipes.read(&path)?;
    let existing = existing_bytes
        .as_ref()
        .map(|bytes| {
            String::from_utf8(bytes.clone()).map_err(|_| EngineError::ImageRecipeUnusable {
                path: path.clone(),
                source: std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    "it is not valid UTF-8",
                ),
            })
        })
        .transpose()?;
    let mut preview = DockerfilePreview {
        action: DockerfileSync::Written,
        previous_hash: existing.as_deref().and_then(custom::header_hash),
        differs_from_render: false,
        warnings: vec![],
        rendered: None,
        existing: existing_bytes,
    };
    if matches!(def.image, AgentImageSource::Download) {
        if existing.is_some() {
            preview.action = DockerfileSync::Unchanged;
        }
        return Ok(preview);
    }
    let rendered = custom::render_dockerfile(def, project_tag)?;
    preview.warnings = rendered.warnings;
    preview.differs_from_render = existing
        .as_ref()
        .is_some_and(|body| body != &rendered.content);
    if let Some(existing) = existing {
        if !existing.starts_with(custom::DOCKERFILE_HEADER_PREFIX) {
            preview.action = DockerfileSync::UserOwned;
            preview.warnings.push(format!(
                "{}; the existing Dockerfile will be built instead of the definition's recipe",
                user_owned_dockerfile_note(&def.name)
            ));
        } else if let AgentOrigin::Custom { sha256, .. } = &def.origin {
            if preview.previous_hash.as_ref() == Some(sha256) {
                preview.action = DockerfileSync::Unchanged;
                if preview.differs_from_render {
                    preview.warnings.push(format!("{} differs from the approved definition's render; the existing Dockerfile will be used. Remove the header line to take ownership, or delete the file to regenerate it", path.display()));
                }
            }
        }
    }
    preview.rendered = Some(rendered.content);
    Ok(preview)
}

/// Synchronize a generated Dockerfile without overwriting a hand-maintained
/// one, in the root `recipes` reads. Reading the recipe and publishing a
/// rendered or downloaded one are file I/O and run on the blocking pool;
/// only the download itself is asynchronous.
pub async fn provision_agent_dockerfile(
    def: &ResolvedAgent,
    recipes: &image_freshness::RecipeReader,
    project_tag: &str,
) -> Result<DockerfilePreview, EngineError> {
    let path = recipes.paths().agent_dockerfile(&def.name);
    let preview = {
        let (def, recipes, project_tag) = (def.clone(), recipes.clone(), project_tag.to_string());
        on_blocking_pool(move || preview_agent_dockerfile(&def, &recipes, &project_tag)).await??
    };
    if preview.action != DockerfileSync::Written {
        return Ok(preview);
    }
    let body = match &preview.rendered {
        Some(content) => content.as_bytes().to_vec(),
        None => download::download_agent_dockerfile(&def.name, project_tag).await?,
    };
    let root = recipes.root().to_path_buf();
    on_blocking_pool(move || download::publish_in_repo(&root, &path, &body)).await??;
    Ok(preview)
}

/// `error` from preparing `def`'s image: for a custom definition with a
/// rendered recipe, wrapped with the `[image]` install steps to check.
pub fn custom_build_error(def: &AgentDefinition, error: EngineError) -> EngineError {
    // A cancelled preparation is not a build failure to explain.
    if matches!(error, EngineError::ImageAcquisitionCancelled) {
        return error;
    }
    match (&def.origin, &def.image) {
        (AgentOrigin::Custom { path, .. }, AgentImageSource::Rendered { spec }) => {
            EngineError::CustomAgentImageFailed {
                source: Box::new(error),
                definition: path.clone(),
                binary: spec.binary.clone(),
                install: spec.install.clone(),
            }
        }
        _ => error,
    }
}

/// [`custom_build_error`]'s text, for callers that report a plain message.
pub fn custom_build_failure(def: &AgentDefinition, error: impl std::fmt::Display) -> String {
    custom_build_error(def, EngineError::Other(error.to_string())).to_string()
}

/// How a caller of [`AgentEngine::ensure_agent_image`] runs the agent.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ImageReadiness {
    /// A launch: a stale or unlabeled image is rebuilt (a failed rebuild
    /// keeps it and reports `image_stale`) and a missing one built. On an
    /// importing runtime an installed image is only checked unless the
    /// enabled local builder would prepare it.
    Launch,
    /// A workflow or squad step whose caller already refreshed its whole
    /// agent pool's stale images once: a missing image is built, an
    /// installed one kept. On an importing runtime the image is imported.
    WorkflowStep,
}

/// Resolve `agent` for `session` on `runtime`: trust first, then the
/// runtime paradigm, before options, kits, Dockerfiles or images can be
/// prepared. Reads definition and trust files.
fn resolve_for_runtime(
    runtime: &dyn AgentRuntimeEngine,
    session: &Session,
    agent: &AgentName,
) -> Result<ResolvedAgent, EngineError> {
    let kit = runtime.capabilities().kit_declarative;
    let def = AgentRegistry::resolve_for_session(session, agent).map_err(|error| {
        if matches!(error, EngineError::UnknownAgent { .. }) {
            AgentRegistry::unknown(
                session.env(),
                agent.as_str(),
                Some(session.definition_root()),
                kit,
            )
        } else {
            error
        }
    })?;
    if kit && def.is_custom() {
        return Err(EngineError::CustomAgentRuntimeUnsupported {
            name: def.name.clone(),
            runtime: runtime.runtime_name().to_string(),
        });
    }
    Ok(def)
}

/// [`AgentEngine::check_agent_cli`]'s rule for `runtime`. Runs the runtime
/// CLI.
fn agent_cli_check(
    runtime: &dyn AgentRuntimeEngine,
    def: &AgentDefinition,
    tag: &str,
) -> Result<(), EngineError> {
    use crate::engine::container::agent_version::{mismatch_message, CliVersionStatus};
    let Some(requirement) = def.cli_version.as_ref() else {
        return Ok(());
    };
    match runtime.probe_agent_cli_version(tag, requirement) {
        CliVersionStatus::Mismatch { found, expected } => Err(EngineError::Config(
            mismatch_message(&def.display_name, &def.name, tag, &found, &expected),
        )),
        CliVersionStatus::Unknown { reason } => {
            tracing::warn!(agent = %def.name, image = tag, %reason, "agent CLI version is unknown; continuing launch");
            Ok(())
        }
        _ => Ok(()),
    }
}

/// Run blocking runtime CLI or file work on the blocking pool.
async fn on_blocking_pool<T: Send + 'static>(
    work: impl FnOnce() -> T + Send + 'static,
) -> Result<T, EngineError> {
    tokio::task::spawn_blocking(work)
        .await
        .map_err(|error| EngineError::Other(format!("agent image worker failed: {error}")))
}

/// Shows an image build of [`AgentEngine::ensure_agent_image`] as the
/// agent setup's "building image" step, around its streamed output.
struct BuildingImageStep<'a, S: ?Sized>(&'a mut S);

impl<S> crate::data::message::UserMessageSink for BuildingImageStep<'_, S>
where
    S: crate::engine::image_prep::ImagePreparationSink + ?Sized,
{
    fn write_message(&mut self, message: crate::data::message::UserMessage) {
        self.0.write_message(message);
    }
    fn replay_queued(&mut self) {
        self.0.replay_queued();
    }
    fn report_image_stale(&mut self, warning: &crate::data::execution_event::ImageStaleWarning) {
        self.0.report_image_stale(warning);
    }
}

impl<S> crate::engine::image_prep::ImagePreparationSink for BuildingImageStep<'_, S>
where
    S: crate::engine::image_prep::ImagePreparationSink + ?Sized,
{
    fn report_step(&mut self, step: &SetupStep, status: StepStatus) {
        self.0.report_step(step, status);
    }
    fn build_started(&mut self, tag: &str) {
        self.0
            .report_step(&AgentSetupStep::BuildingImage.into(), StepStatus::Running);
        self.0.build_started(tag);
    }
    fn build_output(&mut self, line: &str) {
        self.0.build_output(line);
    }
    fn build_finished(&mut self, tag: &str, error: Option<&str>) {
        let status = match error {
            Some(error) => StepStatus::Failed(error.to_string()),
            None => StepStatus::Done,
        };
        self.0
            .report_step(&AgentSetupStep::BuildingImage.into(), status);
        self.0.build_finished(tag, error);
    }
}

pub(crate) fn user_owned_dockerfile_note(name: &str) -> String {
    format!(
        "using hand-maintained .awman/Dockerfile.{name}; delete it to regenerate from {name}.toml"
    )
}

fn custom_auth_env_in(
    env: &crate::data::config::env::EnvSnapshot,
    def: &AgentDefinition,
    overlays: &[String],
) -> Vec<String> {
    let mut seen: std::collections::HashSet<&str> = overlays.iter().map(String::as_str).collect();
    def.auth_env
        .iter()
        .filter(|name| env.get(name).is_some() && seen.insert(name.as_str()))
        .cloned()
        .collect()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum AutoMode {
    #[default]
    Disabled,
    Enabled,
}

/// Options governing how an agent container is invoked.
#[derive(Debug, Default, Clone)]
pub struct AgentRunOptions {
    /// One policy for every host-settings input of this launch. Profiles keep
    /// their separate contract and never consult it.
    pub host_copy: Option<Arc<crate::data::config::host_settings::HostCopyPolicy>>,
    pub staging_cancel: Arc<std::sync::atomic::AtomicBool>,
    pub workspace_plan: Option<Arc<crate::data::project::ResolvedProjectWorkspace>>,
    pub working_dir_override: Option<std::path::PathBuf>,
    pub native_session: Option<crate::data::settings_profile::NativeSessionId>,
    pub profile_state: Option<profile_state::ProfileRunState>,
    /// WI 0070: the execution-private native lifecycle channel mounted at
    /// `/awman/automation` for an interactive automation launch. Container
    /// runtimes only; a sandbox runtime launches without it (native
    /// facility then stays unknown, never claimed).
    pub automation_channel: Option<crate::engine::agent::automation::observer::ChannelMount>,
    /// Caller values are used only for explicit env overlay names.
    pub command_secrets: Option<Arc<crate::data::secret::CommandSecrets>>,
    /// Explicit caller authorization, independent of unattended defaults.
    pub yolo_authorized: bool,
    pub yolo: Option<crate::engine::container::options::YoloMode>,
    pub auto: Option<crate::engine::container::options::AutoMode>,
    pub plan: Option<crate::engine::container::options::PlanMode>,
    /// How awman talks to the agent process's stdio: raw PTY/stdio
    /// (`LaunchMode::Stdio`, the default and today's behaviour) or a
    /// newline-delimited JSON-RPC 2.0 ACP channel (`LaunchMode::Acp`). Threaded
    /// through exactly like `plan`/`yolo`/`auto`; `Default` is `Stdio`, so
    /// existing call sites keep raw-stdio behaviour with no change.
    pub launch_mode: LaunchMode,
    pub allowed_tools: Vec<String>,
    pub disallowed_tools: Vec<String>,
    pub initial_prompt: Option<String>,
    /// The caller sends the launch's first prompt itself, outside the
    /// agent's argv/stdin (interactive automation's guarded injection; ACP
    /// always does). The option builder then leaves `initial_prompt` alone,
    /// and the caller prepends
    /// [`AgentEngine::project_first_prompt_context`] to that first prompt.
    pub first_prompt_out_of_band: bool,
    pub allow_docker: bool,
    pub non_interactive: bool,
    /// Opt in to translated structured stdout for API launches.
    pub structured_output: bool,
    /// Optional explicit model name; if `None`, the engine emits no model flag.
    pub model: Option<String>,
    /// Optional explicit env-passthrough list (name only). If `None`, falls
    /// through to `EffectiveConfig::env_passthrough`.
    pub env_passthrough: Option<Vec<String>>,
    /// User-supplied directory overlays.
    pub directory_overlays: Vec<DirectorySpec>,
    /// Collection-established authority, retained until exclusion resolution.
    pub overlay_declarations: Vec<crate::data::config::overlays::SourcedOverlay>,
    /// Narrowly typed read-only `ssh()` mounts, kept apart from `dir()`.
    pub ssh_directories: Vec<DirectorySpec>,
    /// Host-authored outputs and verified Git sidecars, never parsed from
    /// repository/config/workflow overlay expressions.
    pub command_mounts: Vec<DirectorySpec>,
    /// When true, mount all skill directories.
    pub include_all_skills: bool,
    /// Named skills to mount (when `include_all_skills` is false).
    pub named_skills: Vec<String>,
    /// Override the image tag used for the container and for `image_home_dir`
    /// inspection. When `Some`, this tag is used instead of deriving one from
    /// `session.git_root()`. Needed when the session is rooted at a worktree
    /// but the image was built from the original repo root.
    pub image_tag_override: Option<String>,
    /// Combined, pre-rendered system-prompt text (from `ContextPromptBuilder`).
    pub system_prompt: Option<String>,
    /// Resolved context-directory overlays for this run.
    pub context_overlays: Vec<ContextOverlay>,
    /// `--agent-flag` values the command has scoped to this agent. `Some`
    /// replaces the configured `agents.flags` entry; `None` resolves it from the
    /// session (see [`resolve_agent_flags`]).
    pub agent_flags: Option<Vec<String>>,
    /// Non-secret `KEY=VALUE` env from the run's workflow prerequisite grants
    /// (the fixed `GIT_AUTHOR_*`/`GIT_COMMITTER_*` identity), from
    /// `engine::overlay::prerequisite_grants::agent_container_env`. Empty
    /// outside workflow runs. An explicit `env()` overlay or per-launch
    /// secret of the same name takes precedence.
    pub grant_env: Vec<(String, String)>,
}

/// Extra user arguments appended to `agent`'s launch command: the run's
/// explicit `--agent-flag` list, else the session's effective `agents.flags`.
impl AgentRunOptions {
    pub fn secret_env(&self) -> Vec<(String, crate::data::secret::SecretString)> {
        let granted = granted_env_names(self);
        self.env_passthrough
            .as_deref()
            .unwrap_or_default()
            .iter()
            .filter(|name| !granted.contains(&name.as_str()))
            .filter_map(|name| {
                self.command_secrets
                    .as_ref()?
                    .get(name)
                    .map(|value| (name.clone(), value.clone()))
            })
            .collect()
    }
}

/// The valid names of `run.grant_env` (the run's fixed commit identity).
/// A grant wins over an explicit `env()` passthrough or per-launch secret of
/// the same name, so every container of a run commits as one identity and an
/// unset passthrough can never erase part of it.
fn granted_env_names(run: &AgentRunOptions) -> Vec<&str> {
    run.grant_env
        .iter()
        .map(|(key, _)| key.as_str())
        .filter(|key| crate::data::config::workflows::valid_env_name(key))
        .collect()
}

/// `run.grant_env` with invalid names dropped.
fn grant_env_values(run: &AgentRunOptions) -> Vec<(String, String)> {
    run.grant_env
        .iter()
        .filter(|(key, _)| crate::data::config::workflows::valid_env_name(key))
        .cloned()
        .collect()
}

/// The container options that decide an agent's argv for one launch:
/// entrypoint (with the headless form, `headless_only_flags`,
/// `headless_text_flags` or the interactive model fallback), PTY/ACP
/// selection, structured output, permission modes, tool lists, seeded prompt
/// and model. Pure (no session, no I/O), so the per-agent argv tables are
/// pinned by unit tests against exactly what `build_options` emits. Callers
/// run [`AgentDefinition::validate_run`] first.
pub(crate) fn launch_argv_options(
    def: &AgentDefinition,
    run: &AgentRunOptions,
) -> Result<Vec<ContainerOption>, EngineError> {
    let acp = matches!(run.launch_mode, LaunchMode::Acp);
    let entrypoint = if acp {
        def.entrypoint_for_acp()?
    } else {
        def.entrypoint_for_run(run)
    };
    let mut options = vec![
        ContainerOption::Entrypoint(entrypoint),
        ContainerOption::Interactive(!run.non_interactive),
    ];
    // Select the persistent piped-stdio (`-i`, no PTY) container path when
    // launching over ACP. Emitted only when actually ACP so ordinary stdio
    // launches keep today's PTY/one-shot-piped behaviour untouched.
    if acp {
        options.push(ContainerOption::Acp(true));
    }
    // Exactly one of `headless_text_flags` (in the entrypoint) and the
    // structured format's flags (rendered at resolve) is ever applied.
    if def.uses_structured_output(run) {
        options.push(ContainerOption::AgentOutputFormat(def.output_format));
    }

    if let Some((tokens, position)) = def.native_resume_tokens(run)? {
        options.push(ContainerOption::NativeResume { tokens, position });
    }

    // Mode flags.
    if let Some(y) = run.yolo {
        options.push(ContainerOption::Yolo(y));
    }
    if let Some(a) = run.auto {
        options.push(ContainerOption::Auto(a));
    }
    if let Some(p) = run.plan {
        options.push(ContainerOption::Plan(p));
    }

    // Tool allow/deny lists.
    if !run.allowed_tools.is_empty() {
        options.push(ContainerOption::AllowedTools(run.allowed_tools.clone()));
        if let Some(flag) = &def.allowed_tools_flag {
            options.push(ContainerOption::AllowedToolsFlag(flag.to_string()));
        }
    }
    if !run.disallowed_tools.is_empty() {
        options.push(ContainerOption::DisallowedTools(
            run.disallowed_tools.clone(),
        ));
        if let Some(flag) = &def.disallowed_tools_flag {
            options.push(ContainerOption::DisallowedToolsFlag(flag.to_string()));
        }
    }

    // Resolve per-agent mode flags into literal argv strings. The plan part
    // is this route's native plan delivery (WI 0070).
    let mode_flags = def.mode_flags(run, RunParadigm::Container)?;
    if !mode_flags.is_empty() {
        options.push(ContainerOption::AgentModeFlags(mode_flags));
    }

    // Initial prompt. In interactive mode most agents receive it as a
    // trailing positional arg; agents whose bare positional means something
    // else (opencode: a project dir) declare a delivery flag in their definition.
    // Headless delivery follows each CLI's prompt contract: some expect
    // an argv operand, while the others read stdin.
    if let Some(prompt) = run.initial_prompt.as_ref() {
        options.push(ContainerOption::SeededPrompt(prompt.clone()));
        if def.headless_prompt_in_argv {
            options.push(ContainerOption::HeadlessPromptInArgv(true));
            if let (true, Some(flag)) = (run.non_interactive, &def.headless_prompt_flag) {
                options.push(ContainerOption::HeadlessPromptFlag(flag.clone()));
            }
        }
        if let InteractiveSeedDelivery::Flag(flag) = &def.interactive_seed_delivery {
            options.push(ContainerOption::InteractiveSeedFlag(flag.to_string()));
        }
    }

    // Model flag. With an interactive model fallback the subcommand is part
    // of the entrypoint, so the flag lands after it.
    if let Some(model) = run.model.as_deref() {
        let flag = def.model_flag_for(model)?;
        options.push(ContainerOption::Model { flag });
    }
    Ok(options)
}

/// The execution-private host directory and inner path that hold
/// `relative` (HOME-relative), from a launch's seeded session storage.
fn private_dir<'a>(
    private_dirs: &'a [(String, std::path::PathBuf)],
    relative: &'a Path,
) -> Option<(&'a Path, &'a Path)> {
    private_dirs
        .iter()
        .find(|(base, _)| relative.starts_with(base))
        .map(|(base, dir)| {
            (
                dir.as_path(),
                relative.strip_prefix(base).unwrap_or(relative),
            )
        })
}

/// HOME-relative directory of OpenCode's global configuration.
const OPENCODE_GLOBAL_CONFIG: &str = ".config/opencode";

/// The host directory a container launch delivers as OpenCode's global
/// configuration: the execution-private seeded copy (v2) or the host
/// directory (1.x).
fn plan_global_config_dir(
    session: &Session,
    def: &AgentDefinition,
    private_dirs: &[(String, std::path::PathBuf)],
) -> Option<std::path::PathBuf> {
    match def.plan_config_guard {
        definition::PlanConfigGuard::None => None,
        definition::PlanConfigGuard::OpenCodeV2 => {
            private_dir(private_dirs, Path::new(OPENCODE_GLOBAL_CONFIG))
                .map(|(dir, inner)| dir.join(inner))
        }
        definition::PlanConfigGuard::OpenCodeV1 => {
            private_dir(private_dirs, Path::new(OPENCODE_GLOBAL_CONFIG))
                .map(|(dir, inner)| dir.join(inner))
                .or_else(|| {
                    session
                        .env()
                        .home_dir()
                        .map(|home| home.join(OPENCODE_GLOBAL_CONFIG))
                })
        }
    }
}

/// The definition's Plan-profile guard over the configuration a launch
/// delivers (WI 0070): `global` is the global directory the guest is given
/// (`None` when it is given none, e.g. a sandbox VM), the workspace is
/// `session.git_root()`, and the environment is exactly what the launch
/// passes. Shared by the container and sandbox builders. A no-op for a
/// definition without a guard.
fn verify_plan_config(
    session: &Session,
    def: &AgentDefinition,
    run: &AgentRunOptions,
    env_pass: &[String],
    global: Option<&Path>,
    settings_delivery: bool,
) -> Result<(), EngineError> {
    if def.plan_config_guard == definition::PlanConfigGuard::None {
        return Ok(());
    }
    // Only names the guest really receives: a passthrough name unset on
    // the host is not passed.
    let mut guest_env: Vec<(String, Option<String>)> = env_pass
        .iter()
        .filter_map(|name| {
            session
                .env()
                .get(name)
                .map(|value| (name.clone(), Some(value.to_string())))
        })
        .collect();
    guest_env.extend(
        run.secret_env()
            .into_iter()
            .map(|(name, value)| (name, Some(value.expose().to_string()))),
    );
    guest_env.extend(
        def.static_env
            .iter()
            .map(|(name, value)| (name.clone(), Some(value.clone()))),
    );
    let sources = opencode_plan_guard::collect_opencode_sources(
        &def.name,
        def.plan_config_guard,
        global,
        session.git_root(),
        &guest_env,
    )?;
    for notice in opencode_plan_guard::check_opencode_plan(
        def.plan_config_guard,
        &def.name,
        &sources,
        settings_delivery,
    )? {
        tracing::info!(agent = %def.name, "--plan: {notice}");
    }
    Ok(())
}

/// The Plan-profile guard and private settings patch of a `--plan` launch
/// (WI 0070). `private_dirs` maps each `session_storage_dirs` entry's
/// HOME-relative path to its execution-private host directory, already
/// seeded. A no-op when `--plan` is not requested.
fn prepare_native_plan(
    session: &Session,
    def: &AgentDefinition,
    run: &AgentRunOptions,
    env_pass: &[String],
    private_dirs: &[(String, std::path::PathBuf)],
) -> Result<(), EngineError> {
    let Some(delivery) = def.native_plan_delivery(run, RunParadigm::Container)? else {
        return Ok(());
    };
    verify_plan_config(
        session,
        def,
        run,
        env_pass,
        plan_global_config_dir(session, def, private_dirs).as_deref(),
        delivery.settings.is_some(),
    )?;
    if let Some(settings) = &delivery.settings {
        let relative = Path::new(&settings.home_relative_file);
        let (dir, inner) = private_dir(private_dirs, relative).ok_or_else(|| {
            EngineError::Config(format!(
                "agent '{}' declares a plan settings file outside its private session storage: {}",
                def.name, settings.home_relative_file
            ))
        })?;
        // A `.jsonc` sibling is patched first; its notices are the ones that
        // report an override when only that file exists.
        let jsonc = inner.with_extension("jsonc");
        let mut notices = Vec::new();
        if inner.extension().is_some_and(|e| e == "json")
            && dir.join(&jsonc).symlink_metadata().is_ok()
        {
            notices.extend(crate::engine::overlay::apply_native_settings_patch(
                dir,
                &jsonc,
                &settings.patch,
            )?);
        }
        notices.extend(crate::engine::overlay::apply_native_settings_patch(
            dir,
            inner,
            &settings.patch,
        )?);
        for notice in notices {
            tracing::info!(agent = %def.name, "--plan: {notice}");
        }
    }
    Ok(())
}

/// The session's granted mount authority, or the refusal for a session that
/// must be revalidated first.
fn launch_authority(
    session: &Session,
) -> Result<&crate::data::mount_authority::MountAuthority, EngineError> {
    match session.mount_authority() {
        crate::data::session::SessionMountAuthority::Granted(authority) => Ok(authority),
        crate::data::session::SessionMountAuthority::RevalidationRequired { reason } => {
            Err(EngineError::MountAuthorityRevalidationRequired {
                reason: reason.clone(),
            })
        }
    }
}

fn outside_authority(
    authority: &crate::data::mount_authority::MountAuthority,
    path: &Path,
    error: crate::data::mount_authority::MountAuthorityError,
) -> EngineError {
    EngineError::MountOutsideAuthority {
        path: path.to_path_buf(),
        authority_root: authority.root().to_path_buf(),
        reason: error.to_string(),
    }
}

/// The host directory mounted at `/workspace` must be the session's
/// authorized root, resolved again now: a directory replaced by a symlink
/// after admission, or a root that moved, refuses the launch.
fn check_workspace_authority(session: &Session, host_path: &Path) -> Result<(), EngineError> {
    let authority = launch_authority(session)?;
    authority
        .check_workspace(host_path)
        .map_err(|e| outside_authority(authority, host_path, e))
}

/// Every final host mount that is Git metadata must be inside the authorized
/// root or one of its verified Git directories. Runs on the complete option
/// list, so user overlays and worktree Git mounts are judged alike.
fn check_git_mounts<'a>(
    session: &Session,
    overlays: impl IntoIterator<Item = (&'a Path, &'a Path)>,
) -> Result<(), EngineError> {
    let authority = launch_authority(session)?;
    for (host, guest) in overlays {
        authority
            .check_git_mount(host, guest)
            .map_err(|e| outside_authority(authority, host, e))?;
    }
    Ok(())
}

fn container_overlays(options: &[ContainerOption]) -> impl Iterator<Item = (&Path, &Path)> + Clone {
    options.iter().flat_map(|option| {
        let mounts: Vec<(&Path, &Path)> = match option {
            ContainerOption::Overlay(spec) => vec![(&spec.host_path, &spec.container_path)],
            ContainerOption::ProtectedGit(plan) => plan
                .mounts()
                .iter()
                .map(|m| (m.host(), m.guest()))
                .collect(),
            _ => Vec::new(),
        };
        mounts
    })
}

/// The on-disk identity of every authority-checked mount source of one
/// launch, taken before its first check. The launch is checked again, and
/// each identity compared, at the last point before the options go to the
/// runtime, so a workspace or Git directory swapped (by a link, a rename or
/// a replacement) while the rest of the launch is prepared is refused rather
/// than mounted. Path-based bind mounts leave the interval between that last
/// check and the runtime's own mount call; nothing in the engine runs in it.
#[derive(Debug, Default)]
struct LaunchMountPins {
    sources: Vec<(
        std::path::PathBuf,
        Option<crate::data::mount_authority::SourceIdentity>,
    )>,
}

impl LaunchMountPins {
    fn pin(&mut self, session: &Session, host: &Path) -> Result<(), EngineError> {
        if self.sources.iter().any(|(path, _)| path == host) {
            return Ok(());
        }
        let authority = launch_authority(session)?;
        let identity = crate::data::mount_authority::SourceIdentity::of(host).or_else(|e| {
            // A local invocation over a path that does not exist (an
            // in-memory fixture) has nothing to pin; policy grants fail
            // closed like their authority check.
            if authority.is_policy_granted()
                || !matches!(
                    std::fs::metadata(host),
                    Err(ref error) if error.kind() == std::io::ErrorKind::NotFound
                )
            {
                Err(outside_authority(authority, host, e))
            } else {
                Ok(None)
            }
        })?;
        self.sources.push((host.to_path_buf(), identity));
        Ok(())
    }

    /// Pin the declared Git mounts among `overlays` (the workspace is pinned
    /// separately before its own check).
    fn pin_git_mounts<'a>(
        &mut self,
        session: &Session,
        overlays: impl IntoIterator<Item = (&'a Path, &'a Path)>,
    ) -> Result<(), EngineError> {
        let authority = launch_authority(session)?;
        for (host, guest) in overlays {
            if authority.declares_git_mount(host, guest) {
                self.pin(session, host)?;
            }
        }
        Ok(())
    }

    /// The final check: the workspace and Git mounts of the options about to
    /// be handed to the runtime pass the authority again, and every pinned
    /// source is still the same object.
    fn verify<'a>(
        &self,
        session: &Session,
        overlays: impl IntoIterator<Item = (&'a Path, &'a Path)> + Clone,
    ) -> Result<(), EngineError> {
        let authority = launch_authority(session)?;
        for (host, guest) in overlays.clone() {
            if guest == Path::new(crate::data::workspace::WORKSPACE_GUEST_PATH) {
                check_workspace_authority(session, host)?;
            }
        }
        check_git_mounts(session, overlays)?;
        for (path, pinned) in &self.sources {
            let Some(pinned) = pinned else { continue };
            let now = crate::data::mount_authority::SourceIdentity::of(path)
                .map_err(|e| outside_authority(authority, path, e))?;
            if now.as_ref() != Some(pinned) {
                return Err(EngineError::MountOutsideAuthority {
                    path: path.clone(),
                    authority_root: authority.root().to_path_buf(),
                    reason: "the mount source was replaced while the launch was prepared".into(),
                });
            }
        }
        Ok(())
    }
}

/// Lexical host path, resolved through symlinks when it exists, so two
/// spellings of one directory compare equal.
fn comparable_host_path(path: &Path) -> std::path::PathBuf {
    std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

/// Prove that every OpenCode configuration file the guest can read for a
/// `--plan` launch is the host file the Plan-profile guard inspected
/// (WI 0070). For each protected guest file, the most specific mount that
/// covers it (equal path or an ancestor directory) must map it to the
/// inspected host file; a tmpfs, a different host source, or a file mount
/// replacing it is refused. Runs on the final option list, so it covers user
/// overlays, settings, skills, context, private storage and system prompt
/// mounts alike, with or without a read-only workspace.
fn verify_plan_config_mounts(
    session: &Session,
    def: &AgentDefinition,
    run: &AgentRunOptions,
    container_home: &Path,
    private_dirs: &[(String, std::path::PathBuf)],
    options: &[ContainerOption],
) -> Result<(), EngineError> {
    if def.plan_config_guard == definition::PlanConfigGuard::None
        || def
            .native_plan_delivery(run, RunParadigm::Container)?
            .is_none()
    {
        return Ok(());
    }
    // (guest file, host file the guard read or would have read).
    let mut protected: Vec<(std::path::PathBuf, std::path::PathBuf)> = Vec::new();
    // The primary's stable path even when a step view omits it: an
    // unmounted path is then simply absent from the guest.
    let workspace = run
        .workspace_plan
        .as_ref()
        .map(|p| p.primary_guest_path())
        .unwrap_or_else(|| Path::new(crate::data::workspace::WORKSPACE_GUEST_PATH).to_path_buf());
    let git_root = comparable_host_path(session.git_root());
    for file in opencode_plan_guard::project_config_files() {
        protected.push((workspace.join(&file), git_root.join(&file)));
    }
    if let Some(global) = plan_global_config_dir(session, def, private_dirs) {
        let global = comparable_host_path(&global);
        let guest = container_home.join(OPENCODE_GLOBAL_CONFIG);
        for file in opencode_plan_guard::config_dir_files() {
            protected.push((guest.join(&file), global.join(&file)));
        }
    }
    // (guest path, host source; `None` for memory-backed mounts).
    let mut mounts: Vec<(&Path, Option<&Path>)> = Vec::new();
    for option in options {
        match option {
            ContainerOption::Overlay(spec) => {
                mounts.push((&spec.container_path, Some(&spec.host_path)))
            }
            ContainerOption::AgentSettingsPassthrough(settings) => {
                mounts.extend(settings.overlays.iter().map(|spec| {
                    (
                        spec.container_path.as_path(),
                        Some(spec.host_path.as_path()),
                    )
                }))
            }
            ContainerOption::Tmpfs(path) => mounts.push((path, None)),
            ContainerOption::TemporaryDirectoryMount {
                container_path,
                guard,
                ..
            } => mounts.push((container_path, Some(guard.host_path()))),
            ContainerOption::TemporaryFileMount {
                host_path,
                container_path,
                ..
            }
            | ContainerOption::SystemPromptFile {
                host_path,
                container_path,
                ..
            }
            | ContainerOption::SystemPromptEnvFile {
                host_path,
                container_path,
                ..
            } => mounts.push((container_path, Some(host_path))),
            _ => {}
        }
    }
    for (guest, inspected) in &protected {
        let Some(depth) = mounts
            .iter()
            .filter(|(target, _)| guest.starts_with(target))
            .map(|(target, _)| target.components().count())
            .max()
        else {
            // Not mounted: the guest sees the image's own (absent) file.
            continue;
        };
        for (target, source) in mounts
            .iter()
            .filter(|(target, _)| guest.starts_with(target) && target.components().count() == depth)
        {
            let delivered = source.map(|source| {
                comparable_host_path(source).join(guest.strip_prefix(target).unwrap_or(guest))
            });
            if delivered.as_deref() != Some(inspected.as_path()) {
                return Err(EngineError::AgentModeConflict {
                    agent: def.name.clone(),
                    selector: format!("mount at {}", target.display()),
                    origin: "overlay",
                    reason: format!(
                        "it replaces {} with configuration awman did not verify for --plan; \
                         remove the mount or launch without --plan",
                        guest.display()
                    ),
                });
            }
        }
    }
    Ok(())
}

/// Where a run's agent flags come from, for an `AgentModeConflict`.
fn agent_flags_origin(run: &AgentRunOptions) -> &'static str {
    if run.agent_flags.is_some() {
        "--agent-flag"
    } else {
        "agents.flags"
    }
}

/// The env passthrough list of a launch, without the definition's
/// `plan_env_drop` names when `--plan` is requested. A command secret with
/// one of those names is an explicit request, so it is refused.
fn plan_env_passthrough(
    def: &AgentDefinition,
    run: &AgentRunOptions,
) -> Result<Vec<String>, EngineError> {
    // A granted identity variable is set by the grant, never passed through.
    let granted = granted_env_names(run);
    let names: Vec<String> = run
        .env_passthrough
        .clone()
        .unwrap_or_default()
        .into_iter()
        .filter(|name| !granted.contains(&name.as_str()))
        .collect();
    if !matches!(run.plan, Some(PlanMode::Enabled)) || def.plan_env_drop.is_empty() {
        return Ok(names);
    }
    if let Some((name, _)) = run
        .secret_env()
        .into_iter()
        .find(|(name, _)| def.plan_env_drop.contains(name))
    {
        return Err(EngineError::AgentModeConflict {
            agent: def.name.clone(),
            selector: name,
            origin: "environment",
            reason: "it selects the agent's permissions and would override the native plan \
                     mode; do not pass it with --plan"
                .into(),
        });
    }
    Ok(names
        .into_iter()
        .filter(|name| !def.plan_env_drop.contains(name))
        .collect())
}

/// The names `plan_env_passthrough` removes from this run, for the launch
/// notice (`LaunchPolicy::launch_notices`).
pub fn plan_env_dropped(def: &AgentDefinition, run: &AgentRunOptions) -> Vec<String> {
    if !matches!(run.plan, Some(PlanMode::Enabled)) {
        return Vec::new();
    }
    run.env_passthrough
        .iter()
        .flatten()
        .filter(|name| def.plan_env_drop.contains(name))
        .cloned()
        .collect()
}

pub fn resolve_agent_flags(
    session: &Session,
    agent: &AgentName,
    run: &AgentRunOptions,
) -> Vec<String> {
    match &run.agent_flags {
        Some(values) => values.clone(),
        None => session.effective_config().agent_flags(agent.as_str()),
    }
}

/// `run` with the session's effective `yoloDisallowedTools` added to its
/// disallowed-tools list when the run is a `--yolo` launch. Any other run, or
/// an empty configured list, is returned unchanged (borrowed).
///
/// An agent that cannot deliver a disallowed-tools list on `paradigm` is
/// refused with [`EngineError::YoloDisallowedToolsUnsupported`] — the same
/// fail-closed rule as an explicit list, but naming the config key the list
/// came from.
fn with_yolo_disallowed_tools<'a>(
    session: &Session,
    def: &AgentDefinition,
    run: &'a AgentRunOptions,
    paradigm: RunParadigm,
) -> Result<std::borrow::Cow<'a, AgentRunOptions>, EngineError> {
    use std::borrow::Cow;
    if !matches!(run.yolo, Some(YoloMode::Enabled)) {
        return Ok(Cow::Borrowed(run));
    }
    let configured = session.effective_config().yolo_disallowed_tools();
    if configured.is_empty() {
        return Ok(Cow::Borrowed(run));
    }
    def.validate_tool_restrictions(&[], &configured, paradigm)
        .map_err(|_| EngineError::YoloDisallowedToolsUnsupported {
            agent: def.name.clone(),
            tools: configured.clone(),
        })?;
    let mut merged = run.clone();
    for tool in configured {
        if !merged.disallowed_tools.contains(&tool) {
            merged.disallowed_tools.push(tool);
        }
    }
    Ok(Cow::Owned(merged))
}

/// Writable scratch directory of a read-only workspace launch.
pub const READ_ONLY_SCRATCH_PATH: &str = "/awman/scratch";
/// Environment variable naming [`READ_ONLY_SCRATCH_PATH`] inside the container.
pub const READ_ONLY_SCRATCH_ENV: &str = "AWMAN_SCRATCH";

fn emit_read_only_workspace_env(
    def: &AgentDefinition,
    container_home: &str,
    read_only: bool,
    options: &mut Vec<ContainerOption>,
) -> Result<(), EngineError> {
    if !read_only {
        return Ok(());
    }
    if !crate::data::workspace::is_normalized_guest_path(Path::new(container_home))
        || Path::new(container_home).starts_with(crate::data::workspace::WORKSPACE_GUEST_PATH)
    {
        return Err(EngineError::Config(
            "read-only workspace requires an absolute writable agent home outside /workspace"
                .into(),
        ));
    }
    let mut redirects = vec![
        (
            "XDG_CACHE_HOME".to_owned(),
            format!("{}/.cache", container_home.trim_end_matches('/')),
        ),
        (
            "XDG_STATE_HOME".to_owned(),
            format!("{}/.local/state", container_home.trim_end_matches('/')),
        ),
        (
            "TMPDIR".to_owned(),
            crate::data::workspace::SCRATCH_TMPFS_PATH.into(),
        ),
    ];
    for redirect in &def.read_only_workspace_redirects {
        if redirect.home_relative_path.is_empty()
            || redirect.home_relative_path.contains(['\\', ':', ',', '\0'])
            || redirect
                .home_relative_path
                .split('/')
                .any(|part| matches!(part, "" | "." | ".."))
        {
            return Err(EngineError::Config(format!(
                "invalid read-only workspace redirect path: {}",
                redirect.home_relative_path
            )));
        }
        redirects.push((
            redirect.env_var.clone(),
            format!(
                "{}/{}",
                container_home.trim_end_matches('/'),
                redirect.home_relative_path
            ),
        ));
    }
    for (key, path) in redirects {
        // Explicit env() overlays and per-launch secrets take precedence.
        if !options.iter().any(|option| match option {
            ContainerOption::EnvPassthrough(var) => var.0 == key,
            ContainerOption::EnvLiteral(var) => var.key == key,
            ContainerOption::EnvOverride { key: name, .. } => name == &key,
            _ => false,
        }) {
            options.push(ContainerOption::EnvLiteral(EnvLiteral { key, value: path }));
        }
    }
    Ok(())
}

#[derive(Clone)]
pub struct AgentEngine {
    overlay_engine: Arc<OverlayEngine>,
    runtime: Arc<dyn AgentRuntimeEngine>,
    /// Who registers credential-refresh leases for the containers this engine
    /// builds options for (F-38). `None` — the default — disables leases, the
    /// same behaviour the absent process-global monitor used to produce.
    lease_factory: Option<crate::engine::credential_refresh::LeaseFactoryHandle>,
    /// Mount the session workspace read-only (pulled leases with
    /// `exec.read_only`), with a writable scratch directory at
    /// [`READ_ONLY_SCRATCH_PATH`]. The agent home stays writable.
    read_only_workspace: bool,
    lease_workspace_scope: Option<std::path::PathBuf>,
    exclusion_session: Option<Session>,
}

impl AgentEngine {
    pub(crate) fn overlay_engine(&self) -> &OverlayEngine {
        &self.overlay_engine
    }
    pub fn new(overlay_engine: Arc<OverlayEngine>, runtime: Arc<dyn AgentRuntimeEngine>) -> Self {
        Self {
            overlay_engine,
            runtime,
            lease_factory: None,
            read_only_workspace: false,
            lease_workspace_scope: None,
            exclusion_session: None,
        }
    }

    /// Mount `/workspace` read-only for every launch this engine prepares.
    /// A runtime that cannot enforce it (see
    /// [`crate::engine::agent_runtime::Capabilities::read_only_workspace`])
    /// refuses the launch rather than mounting the workspace writable.
    pub fn with_read_only_workspace(mut self, read_only: bool) -> Self {
        self.read_only_workspace = read_only;
        self
    }

    /// Scope every final host bind to this lease's clone. Private and sibling
    /// lease state may never be exposed through an extra overlay.
    pub fn with_lease_workspace_scope(mut self, clone: std::path::PathBuf) -> Self {
        self.lease_workspace_scope = Some(clone);
        self
    }

    pub fn is_lease_workspace(&self) -> bool {
        self.lease_workspace_scope.is_some()
    }
    pub fn read_only_workspace(&self) -> bool {
        self.read_only_workspace
    }

    /// The `/workspace` mount, plus the writable scratch directory when the
    /// workspace is read-only.
    fn workspace_mounts(&self, session: &Session) -> Result<Vec<ContainerOption>, EngineError> {
        use crate::engine::container::options::{MountGuard, OverlayPermission, OverlaySpec};
        let spec = WorkspaceMountSpec::new(
            session.git_root(),
            WorkspaceAccess::from_read_only(self.read_only_workspace),
        );
        check_workspace_authority(session, &spec.host_path)?;
        let permission = if spec.access.is_read_only() {
            if !self.runtime.capabilities().read_only_workspace() {
                return Err(read_only_unsupported(self.runtime.display_name()));
            }
            OverlayPermission::ReadOnly
        } else {
            OverlayPermission::ReadWrite
        };
        let mut mounts = vec![
            ContainerOption::ReadOnlyWorkspace(spec.access.is_read_only()),
            ContainerOption::Overlay(OverlaySpec {
                host_path: spec.host_path,
                container_path: spec.guest_path,
                permission,
            }),
        ];
        mounts.extend(spec.tmpfs.into_iter().map(ContainerOption::Tmpfs));
        if self.read_only_workspace {
            let scratch = tempfile::Builder::new()
                .prefix("awman-scratch-")
                .tempdir_in(session.env().temp_dir())
                .map_err(|e| EngineError::Other(format!("create scratch directory: {e}")))?;
            mounts.push(ContainerOption::TemporaryDirectoryMount {
                container_path: std::path::PathBuf::from(READ_ONLY_SCRATCH_PATH),
                env_var: Some(READ_ONLY_SCRATCH_ENV.to_string()),
                guard: MountGuard::new_dir(scratch),
            });
        }
        Ok(mounts)
    }

    /// Attach the credential-refresh lease factory this engine's launches
    /// should register with. The command layer calls this when the effective
    /// config enables `authRefresh`; leaving it off keeps leases disabled.
    pub fn with_lease_factory(
        mut self,
        factory: Option<crate::engine::credential_refresh::LeaseFactoryHandle>,
    ) -> Self {
        self.lease_factory = factory;
        self
    }

    /// The runtime this engine prepares agents on. Callers that only need to
    /// ask whether an image exists take a cheap clone rather than a second
    /// handle of their own (F-40b replaced `container_runtime_arc`, which
    /// forced them to name the container tier).
    pub fn runtime(&self) -> &Arc<dyn AgentRuntimeEngine> {
        &self.runtime
    }

    /// [`Self::ensure_agent_image`] for a launch: what every launch command
    /// must use. The builtin runtime's image source and builder setting come
    /// from the session's own layered config.
    pub async fn ensure_available_for_session<S>(
        &self,
        session: &Session,
        agent: &AgentName,
        cancel: &tokio_util::sync::CancellationToken,
        sink: &mut S,
    ) -> Result<(), EngineError>
    where
        S: crate::engine::image_prep::ImagePreparationSink + ?Sized,
    {
        self.ensure_agent_image(session, agent, ImageReadiness::Launch, cancel, sink)
            .await
    }

    /// [`Self::ensure_available_for_session`] for a launch that already
    /// admitted `definition`: the image is prepared from that definition,
    /// never one resolved again by name after admission.
    pub async fn ensure_available_for_definition<S>(
        &self,
        session: &Session,
        agent: &AgentName,
        definition: &ResolvedAgent,
        cancel: &tokio_util::sync::CancellationToken,
        sink: &mut S,
    ) -> Result<(), EngineError>
    where
        S: crate::engine::image_prep::ImagePreparationSink + ?Sized,
    {
        self.ensure_agent_image_from(
            session,
            agent,
            Some(definition),
            ImageReadiness::Launch,
            cancel,
            sink,
        )
        .await
    }

    /// The one Layer 1 entry that makes `agent`'s image ready to run for
    /// `session`, keyed on the session's image setup root
    /// ([`crate::engine::image_prep::image_setup_root`]): its git root, or
    /// its project-owned setup folder.
    ///
    /// A kit runtime launches the kit `awman ready` prepared and is skipped.
    /// A lease session runs the content-keyed images lease provisioning
    /// prepared (an agent outside them is refused). Otherwise the agent's
    /// generated Dockerfile is synchronized first; a building runtime then
    /// prepares the setup root's images through
    /// [`image_freshness::prepare_session_images`] (a repository root needs
    /// its project base from `awman ready --build` first) and an importing
    /// runtime through the preparer of that root's image family. Every
    /// lookup, file read and build runs on the blocking pool, under the
    /// shared build leases, from staged recipes. Last, the CLI inside the
    /// image must be the definition's pinned major.
    ///
    /// Errors are typed: a custom definition's build failure is wrapped
    /// with its `[image]` install steps ([`custom_build_error`]). A fired
    /// `cancel` (the invocation's) stops builds and imports and fails with
    /// [`EngineError::ImageAcquisitionCancelled`].
    pub async fn ensure_agent_image<S>(
        &self,
        session: &Session,
        agent: &AgentName,
        readiness: ImageReadiness,
        cancel: &tokio_util::sync::CancellationToken,
        sink: &mut S,
    ) -> Result<(), EngineError>
    where
        S: crate::engine::image_prep::ImagePreparationSink + ?Sized,
    {
        self.ensure_agent_image_from(session, agent, None, readiness, cancel, sink)
            .await
    }

    /// [`Self::ensure_agent_image`] from an admitted definition, or one
    /// resolved here when the caller has none.
    pub(crate) async fn ensure_agent_image_from<S>(
        &self,
        session: &Session,
        agent: &AgentName,
        admitted: Option<&ResolvedAgent>,
        readiness: ImageReadiness,
        cancel: &tokio_util::sync::CancellationToken,
        sink: &mut S,
    ) -> Result<(), EngineError>
    where
        S: crate::engine::image_prep::ImagePreparationSink + ?Sized,
    {
        use crate::engine::agent_runtime::ImageAcquisition;
        let acquisition = self.runtime.capabilities().image_acquisition;
        if acquisition == ImageAcquisition::Kit {
            return Ok(());
        }
        if cancel.is_cancelled() {
            return Err(EngineError::ImageAcquisitionCancelled);
        }
        let def = match admitted {
            Some(definition) => definition.clone(),
            None => self.resolve_definition_off_executor(session, agent).await?,
        };
        if let Some(images) = session.lease_images() {
            // Lease images are content-keyed and already provisioned, but the
            // CLI inside still has to be the pinned major.
            let Some(tag) = images.agents.get(agent.as_str()) else {
                return Err(EngineError::Config(format!(
                    "agent '{agent}' was not provisioned for this lease; include it in the \
                     workflow agent pool"
                )));
            };
            return self.verify_agent_cli(&def, tag).await;
        }
        let root = crate::engine::image_prep::image_setup_root(session);
        let recipes = image_freshness::RecipeReader::for_setup_root(&root);
        let tag = session.agent_image_tag(agent.as_str());
        let sync = provision_agent_dockerfile(&def, &recipes, &session.project_image_tag()).await?;
        for warning in &sync.warnings {
            sink.write_message(crate::data::message::UserMessage {
                level: crate::data::message::MessageLevel::Warning,
                text: warning.clone(),
            });
        }
        let installed_before =
            sync.definition_changed() && def.is_custom() && self.image_installed(&tag).await?;
        let mut sink = BuildingImageStep(sink);
        use crate::data::message::UserMessageSink as _;
        let prepared = match acquisition {
            ImageAcquisition::Import => {
                self.import_agent_image(session, &root, &def, &tag, readiness, cancel, &mut sink)
                    .await
            }
            _ => {
                self.build_agent_image(session, &root, agent, readiness, cancel, &mut sink)
                    .await
            }
        };
        prepared.map_err(|error| custom_build_error(&def, error))?;
        if installed_before {
            sink.write_message(crate::data::message::UserMessage {
                level: crate::data::message::MessageLevel::Warning,
                text: format!(
                    "agent definition '{agent}' changed since its image was built; run 'awman \
                     ready --agent {agent} --build'"
                ),
            });
        }
        if !self.image_installed(&tag).await? {
            // A building runtime had no recipe to build the image from.
            let dockerfile = recipes.paths().agent_dockerfile(agent.as_str());
            let recipe = tokio::fs::try_exists(&dockerfile)
                .await
                .map_err(|e| EngineError::io(&dockerfile, e))?;
            return Err(match acquisition {
                ImageAcquisition::Build if !recipe => EngineError::AgentDockerfileMissing {
                    agent: agent.to_string(),
                    path: dockerfile,
                },
                _ => EngineError::ImageStageFailed {
                    agent: Some(agent.to_string()),
                    tag,
                    stage: crate::engine::error::ImageStage::Missing,
                    reason: "it was not prepared".into(),
                },
            });
        }
        self.verify_agent_cli(&def, &tag).await
    }

    /// A building runtime: the setup root's project image (a repository's
    /// must already be installed) and `agent`'s image, decided and built by
    /// [`image_freshness::prepare_session_images`].
    async fn build_agent_image(
        &self,
        session: &Session,
        root: &crate::data::project::SetupRoot,
        agent: &AgentName,
        readiness: ImageReadiness,
        cancel: &tokio_util::sync::CancellationToken,
        sink: &mut (impl crate::engine::image_prep::ImagePreparationSink + ?Sized),
    ) -> Result<(), EngineError> {
        // Agent images are layered FROM the project image. A repository's is
        // built by `awman ready --build`; a project-owned setup folder's is
        // part of its family and built here when missing.
        let project_tag = session.project_image_tag();
        if !root.is_project_owned() && !self.image_installed(&project_tag).await? {
            return Err(EngineError::AgentRequiresProjectImage { tag: project_tag });
        }
        let inputs =
            image_freshness::SessionImageInputs::for_setup_root(root, &session.effective_config())?;
        // Whether an image that cannot be inspected fails closed follows
        // from the inputs: a project-owned root pins the image identity it
        // runs (F02) on every path; a repository keeps it with a warning.
        let missing = match readiness {
            ImageReadiness::Launch => image_freshness::MissingImages::Build,
            ImageReadiness::WorkflowStep => image_freshness::MissingImages::BuildMissingOnly,
        };
        image_freshness::prepare_session_images_until(
            self.runtime.clone(),
            &inputs,
            &[agent.to_string()],
            missing,
            cancel,
            sink,
        )
        .await?;
        Ok(())
    }

    /// An importing runtime: `agent`'s image prepared by the preparer of the
    /// setup root's image family with the session's builtin settings.
    #[allow(clippy::too_many_arguments)]
    async fn import_agent_image(
        &self,
        session: &Session,
        root: &crate::data::project::SetupRoot,
        def: &ResolvedAgent,
        tag: &str,
        readiness: ImageReadiness,
        cancel: &tokio_util::sync::CancellationToken,
        sink: &mut (impl crate::engine::image_prep::ImagePreparationSink + ?Sized),
    ) -> Result<(), EngineError> {
        use crate::engine::image_prep::{AgentImagePreparer, BuildPolicy, ImageBuildContext};
        let config = session.effective_config();
        let mut preparer = AgentImagePreparer::new(
            config.builtin_settings()?,
            self.runtime.clone(),
            crate::data::fs::data_paths::data_home(config.env())?.into(),
            // Default agent = the configured one, as `ready` and preflight
            // use it, so a single-image default source is refused for any
            // other agent here too.
            ImageBuildContext::for_session(session, session.configured_agent().as_str()),
        )
        .with_setup_root(root.clone())
        .with_definition_env(session.env().clone())
        .with_definition(def.clone())
        .with_cancel(cancel);
        let fallback = match readiness {
            ImageReadiness::Launch => BuildPolicy::CheckOnly,
            ImageReadiness::WorkflowStep => BuildPolicy::ImportOnly,
        };
        preparer
            .prepare_for_run(tag, &def.name, fallback, sink)
            .await
    }

    /// Whether `tag` is installed, asked on the blocking pool. A failed
    /// lookup fails closed with [`EngineError::ImageUnverifiable`].
    pub(crate) async fn image_installed(&self, tag: &str) -> Result<bool, EngineError> {
        let (runtime, lookup) = (self.runtime.clone(), tag.to_string());
        on_blocking_pool(move || runtime.image_exists(&lookup))
            .await?
            .map_err(|source| EngineError::ImageUnverifiable {
                tag: tag.to_string(),
                source: Box::new(source),
            })
    }

    /// [`Self::resolve_definition`] on the blocking pool: resolution reads
    /// definition and trust files.
    pub(crate) async fn resolve_definition_off_executor(
        &self,
        session: &Session,
        agent: &AgentName,
    ) -> Result<ResolvedAgent, EngineError> {
        let (session, agent) = (session.clone(), agent.clone());
        let runtime = self.runtime.clone();
        on_blocking_pool(move || resolve_for_runtime(runtime.as_ref(), &session, &agent)).await?
    }

    /// [`Self::check_agent_cli`] on the blocking pool: the probe runs the
    /// runtime CLI.
    async fn verify_agent_cli(&self, def: &ResolvedAgent, tag: &str) -> Result<(), EngineError> {
        if def.cli_version.is_none() {
            return Ok(());
        }
        let (runtime, def, tag) = (self.runtime.clone(), def.clone(), tag.to_string());
        on_blocking_pool(move || agent_cli_check(runtime.as_ref(), &def, &tag)).await?
    }

    /// WI 0157: refuse to launch an image whose CLI reports the wrong
    /// major. Missing or unparseable metadata is advisory. Probes the same binary the launch executes
    /// (`cli_version.binary == interactive_entrypoint[0]`) inside the image,
    /// once per image identity. Probe failures warn and never gate launch.
    fn check_agent_cli(&self, def: &AgentDefinition, tag: &str) -> Result<(), EngineError> {
        agent_cli_check(self.runtime.as_ref(), def, tag)
    }

    /// This session's builtin launch settings (default vCPUs and memory,
    /// network policy) when the engine's runtime sizes and confines each
    /// launch from them (`Capabilities::per_launch_vm_settings`), resolved
    /// from the session's own `EffectiveConfig` for every launch; `None` for
    /// every other runtime, which has no use for them and must not fail on a
    /// `builtin` block it never reads.
    ///
    /// `build_options` carries the value as `ContainerOption::BuiltinLaunch`.
    /// Background setup/teardown launches pass it in their
    /// `BackgroundLaunchRequest`.
    pub(crate) fn builtin_launch_settings(
        &self,
        session: &Session,
    ) -> Result<Option<BuiltinLaunchSettings>, EngineError> {
        if !self.runtime.capabilities().per_launch_vm_settings {
            return Ok(None);
        }
        Ok(Some(session.effective_config().builtin_launch_settings()?))
    }

    /// The common launch boundary: trust first, then the runtime paradigm,
    /// before options, kits, Dockerfiles or images can be prepared.
    pub(crate) fn resolve_definition(
        &self,
        session: &Session,
        agent: &AgentName,
    ) -> Result<ResolvedAgent, EngineError> {
        resolve_for_runtime(self.runtime.as_ref(), session, agent)
    }

    /// Discovery alone is insufficient: deleted, unapproved and unsupported agents
    /// must not be offered to a workflow leader. Keep each failure visible by name.
    pub(crate) fn filter_available_agents(
        &self,
        session: &Session,
        discovered: Vec<(String, std::path::PathBuf)>,
    ) -> (Vec<(String, std::path::PathBuf)>, Vec<String>) {
        let mut available = Vec::new();
        let mut warnings = Vec::new();
        for (name, path) in discovered {
            let result = AgentName::new(&name)
                .map_err(EngineError::from)
                .and_then(|agent| self.resolve_definition(session, &agent));
            match result {
                Ok(_) => available.push((name, path)),
                Err(error) => warnings.push(format!("agent '{name}' is unavailable: {error}")),
            }
        }
        (available, warnings)
    }

    /// Build the `ContainerOption` list for running an agent container.
    pub fn build_options(
        &self,
        session: &Session,
        agent: &AgentName,
        run: &AgentRunOptions,
    ) -> Result<Vec<ContainerOption>, EngineError> {
        self.build_options_with_credentials(session, agent, run, &AgentCredentials::default())
    }

    /// Build container options while carrying a resolved credential delivery.
    /// The ordinary `build_options` wrapper deliberately remains credential-free
    /// for existing callers that only prepare a command preview.
    pub fn build_options_with_credentials(
        &self,
        session: &Session,
        agent: &AgentName,
        run: &AgentRunOptions,
        credentials: &AgentCredentials,
    ) -> Result<Vec<ContainerOption>, EngineError> {
        let definition = self.resolve_definition(session, agent)?;
        self.build_options_for(session, agent, &definition, run, credentials)
    }

    /// [`Self::build_options_with_credentials`] for a caller that already
    /// admitted `definition`: the definition is never resolved again by name.
    pub fn build_options_for(
        &self,
        session: &Session,
        agent: &AgentName,
        definition: &ResolvedAgent,
        run: &AgentRunOptions,
        credentials: &AgentCredentials,
    ) -> Result<Vec<ContainerOption>, EngineError> {
        let mut pins = LaunchMountPins::default();
        let options =
            self.build_container_options(session, agent, definition, run, credentials, &mut pins)?;
        if let Some(plan) = &run.workspace_plan {
            plan.verify_sources()
                .map_err(|e| EngineError::Config(e.to_string()))?;
        } else {
            pins.verify(session, container_overlays(&options))?;
        }
        // Validate the complete union even for inspection-only option callers.
        let resolved = crate::engine::container::options::ResolvedContainerOptions::resolve_in(
            options.clone(),
            session.env(),
        )?;
        resolved.validate_read_only_workspace()?;
        Ok(options)
    }

    /// The container option list, with the identity of every
    /// authority-checked source recorded in `pins` before its check.
    /// The protected view of a Default workspace. All launchers, including
    /// direct engine callers, derive it from the session's authorized root.
    /// Named projects carry one such plan per mounted repository instead.
    pub fn protected_workspace_options(
        &self,
        session: &Session,
        guest: &Path,
        access: crate::data::workspace::WorkspaceAccess,
    ) -> Result<Vec<ContainerOption>, EngineError> {
        check_workspace_authority(session, session.git_root())?;
        let git = crate::engine::git::GitEngine::with_env(session.env().clone());
        let plan =
            git.protected_git_mounts(session.git_root(), session.git_root(), guest, access)?;
        if let Some(plan) = plan {
            let authority = launch_authority(session)?;
            authority
                .check_protected_git(&plan)
                .map_err(|e| outside_authority(authority, plan.layout().checkout_root(), e))?;
            check_git_mounts(session, plan.mounts().iter().map(|m| (m.host(), m.guest())))?;
            crate::engine::container::options::protected_git::require_view_support(
                &[&plan],
                self.runtime.protected_git_view(),
                self.runtime.display_name(),
            )?;
            Ok(vec![ContainerOption::ProtectedGit(plan)])
        } else {
            Ok(vec![
                ContainerOption::NoGitView,
                ContainerOption::GitAliasBoundary {
                    checkout: session.git_root().into(),
                    roots: launch_authority(session)?.unmounted_git_roots(),
                },
            ])
        }
    }

    fn build_container_options(
        &self,
        session: &Session,
        agent: &AgentName,
        def: &ResolvedAgent,
        run: &AgentRunOptions,
        credentials: &AgentCredentials,
        pins: &mut LaunchMountPins,
    ) -> Result<Vec<ContainerOption>, EngineError> {
        let def = def.clone();
        let resolution = self.agent_workspace_exclusions(session, agent, run)?;
        self.require_workspace_exclusions(&resolution)?;
        let mut filtered_run = run.clone();
        resolution.retain_surviving(
            &mut filtered_run.directory_overlays,
            self.workspace_exclusion_session(session).working_dir(),
        );
        if !resolution.plans().is_empty() || !resolution.warnings().is_empty() {
            for directory in &mut filtered_run.directory_overlays {
                directory.host = crate::data::fs::OverlayPathResolver::make_absolute_with_cwd(
                    &directory.host,
                    self.workspace_exclusion_session(session).working_dir(),
                )
                .to_string_lossy()
                .into_owned();
            }
        }
        let run = &filtered_run;
        let view = self
            .project_view_for(session, agent, run)?
            .map(|view| view.with_workspace_exclusions(resolution.plans().to_vec()))
            .transpose()
            .map_err(|e| EngineError::Config(e.to_string()))?;
        if session
            .lease_images()
            .is_some_and(|images| !images.agents.contains_key(agent.as_str()))
        {
            return Err(EngineError::Config(format!("agent '{agent}' was not provisioned for this lease; include it in the workflow agent pool")));
        }
        if self.read_only_workspace {
            if !self.runtime.capabilities().read_only_workspace() {
                return Err(read_only_unsupported(self.runtime.display_name()));
            }
            if run.allow_docker {
                return Err(EngineError::Config(
                    "docker() gives the agent the host Docker daemon, which can write to the workspace".into(),
                ));
            }
        }
        if let Some(v) = &view {
            Self::preflight_project_definition(v, &def, run.launch_mode)?;
        }
        let mut project_run = run.clone();
        if let Some(view) = &view {
            match Self::project_prompt_channel(&def, run.launch_mode)? {
                definition::ProjectPromptChannel::SystemPrompt => {
                    let section =
                        crate::engine::context_prompt::ProjectPromptSection::for_plan(view)?;
                    project_run.system_prompt =
                        Some(crate::engine::context_prompt::with_project_section(
                            &section,
                            run.system_prompt.clone(),
                        ));
                }
                // No declared system-prompt delivery (a custom definition):
                // the rendered context leads the launch's first prompt. A
                // transport that sends that prompt out of band composes the
                // same text itself (`project_first_prompt_context`).
                definition::ProjectPromptChannel::InitialPrompt => {
                    let context = Self::first_prompt_context(view, &def, run)?;
                    project_run.system_prompt = None;
                    if let (Some(context), false) = (
                        context,
                        run.first_prompt_out_of_band || run.launch_mode == LaunchMode::Acp,
                    ) {
                        project_run.initial_prompt = Some(definition::with_project_context(
                            &context,
                            run.initial_prompt.as_deref(),
                        ));
                    }
                }
            }
        } else if run.system_prompt.is_some() {
            let section = crate::engine::context_prompt::ProjectPromptSection::for_default(
                crate::data::workspace::WorkspaceAccess::from_read_only(self.read_only_workspace),
            );
            project_run.system_prompt = Some(crate::engine::context_prompt::with_project_section(
                &section,
                run.system_prompt.clone(),
            ));
        }
        let run = &project_run;
        // A `--yolo` launch carries the configured `yoloDisallowedTools`.
        let yolo_run = with_yolo_disallowed_tools(session, &def, run, RunParadigm::Container)?;
        let run: &AgentRunOptions = &yolo_run;
        if run.allow_docker
            && self
                .runtime
                .runtime_kind()
                .is_some_and(|kind| kind != crate::data::config::runtime::RuntimeKind::Docker)
        {
            return Err(EngineError::UnsupportedOnRuntime {
                runtime: self.runtime.display_name(),
                operation: "docker()",
            });
        }
        if self.lease_workspace_scope.is_some() && run.allow_docker {
            return Err(EngineError::Config(
                "leases cannot expose the host Docker socket".into(),
            ));
        }
        // Plan-mode support, ACP support and the plan/yolo conflict are all
        // definition facts, checked identically on both paradigms.
        def.validate_run(run, RunParadigm::Container)?;
        // Resolved first so a repo block that cannot be honoured (a widening
        // network policy, a foreign state directory) fails this launch before
        // anything else is prepared for it.
        let builtin_launch = self.builtin_launch_settings(session)?;

        let image_tag = session
            .lease_images()
            .and_then(|images| images.agents.get(agent.as_str()))
            .cloned()
            .or_else(|| run.image_tag_override.clone())
            .unwrap_or_else(|| session.agent_image_tag(agent.as_str()));
        self.check_agent_cli(&def, &image_tag)?;
        let image = ImageRef::new(image_tag.clone());
        // Every container of a named-project invocation runs the image revision
        // its first container used (F02); a rebuild mid-run is refused here.
        if let Some(plan) = &run.workspace_plan {
            if let Ok(Some(meta)) = self.runtime.inspect_image(&image_tag) {
                plan.pin_image(&image_tag, &meta.id)
                    .map_err(|e| EngineError::Config(e.to_string()))?;
            }
        }
        // ACP launches use the agent's ACP entrypoint (e.g. `cline --acp`) and
        // select the persistent piped-stdio container path instead of a PTY, so
        // the JSON-RPC 2.0 framing never passes through a terminal's cooked-mode
        // layer. The guard above has already rejected `Acp` for any agent whose
        // definition lacks an `acp_entrypoint`, so `entrypoint_for_acp` cannot fail
        // here in practice — the `?` is defence-in-depth.
        let acp = matches!(run.launch_mode, LaunchMode::Acp);
        let mut options = vec![
            ContainerOption::AgentIdentity {
                agent: agent.as_str().to_owned(),
                model: run.model.clone(),
            },
            ContainerOption::Image(image),
            ContainerOption::AllowDocker(run.allow_docker),
            ContainerOption::Label {
                key: "awman.session".into(),
                value: session.id().to_string(),
            },
        ];
        if let Some(launch) = builtin_launch {
            options.push(ContainerOption::BuiltinLaunch(launch));
        }
        options.push(ContainerOption::ProgramStatus(
            crate::engine::agent_runtime::program_status::ProgramStatusBridgeConfig {
                enabled: session.effective_config().program_status_enabled(),
                answer_queries: false,
            },
        ));

        // Entrypoint, modes, tools, seed and model: the agent's argv contract,
        // pure and shared with the argv unit tests.
        options.extend(launch_argv_options(&def, run)?);
        seeded_prompt::stage_large_argv_prompt(session.env(), &def, run, &mut options)?;

        // User-configured extra agent args (`agents.flags` / `--agent-flag`). One
        // that the entrypoint already carries for this launch (codex
        // `--no-daemon` on an interactive launch, cursor `--trust` on a
        // headless one) is dropped, not doubled; the command layer warns
        // about it (`LaunchPolicy::warn_config`). An ACP entrypoint carries
        // none of them.
        let mut agent_flags = resolve_agent_flags(session, agent, run);
        def.verify_resume_flags(run, &agent_flags)?;
        if !acp {
            let managed = def.entrypoint_managed_flags(run.non_interactive);
            agent_flags.retain(|flag| !managed.contains(flag));
        }
        // A provider selector that contradicts --plan is refused; a matching
        // duplicate is dropped once (WI 0070).
        let agent_flags =
            def.reconcile_agent_flags_for_plan(run, agent_flags, agent_flags_origin(run))?;
        if !agent_flags.is_empty() {
            options.push(ContainerOption::AgentFlags(agent_flags));
        }

        // Env passthrough. A --plan launch does not pass names that would
        // select an incompatible starting mode in the guest (the host
        // environment is never modified); a caller-supplied secret of that
        // name is explicit, so it is refused instead.
        let env_pass = plan_env_passthrough(&def, run)?;
        let env_pass = env_pass.as_slice();
        let auth_env = custom_auth_env_in(session.env(), &def, env_pass);
        let mut emitted = std::collections::HashSet::new();
        for name in env_pass.iter().chain(auth_env.iter()) {
            if !emitted.insert(name) {
                continue;
            }
            options.push(ContainerOption::EnvPassthrough(EnvVar(name.clone())));
        }
        // Secret overrides never enter EnvSnapshot or literal env options.
        // The backend passes only `-e NAME` in argv, with the value in the
        // runtime child environment; an unrequested name is never injected.
        options.extend(
            run.secret_env()
                .into_iter()
                .map(|(key, value)| ContainerOption::EnvOverride { key, value }),
        );

        // Per-agent static env vars, from the one per-agent table.
        for (key, value) in &def.static_env {
            options.push(ContainerOption::EnvLiteral(
                crate::engine::container::options::EnvLiteral {
                    key: key.clone(),
                    value: value.clone(),
                },
            ));
        }
        // Workflow grant env (the run's fixed commit identity). Delivered
        // like a secret override (`-e NAME`, value in the runtime child env)
        // so the values are registered for output redaction, exactly as for
        // setup and teardown phase containers.
        for (key, value) in grant_env_values(run) {
            options.push(ContainerOption::EnvOverride {
                key,
                value: crate::data::secret::SecretString::new(value),
            });
        }

        // Mount the project source into the container's working directory.
        if let Some(view) = &view {
            view.verify_sources()
                .map_err(|e| EngineError::Config(e.to_string()))?;
            options.extend(crate::engine::container::options::project_workspace_options(view));
            if run.launch_mode == LaunchMode::Stdio {
                if let definition::AdditionalDirsMode::Flag(flag) = &def.additional_dirs {
                    for (path, _) in view.additional_dirs() {
                        options.push(ContainerOption::AgentAddDir {
                            flag: flag.clone(),
                            container_path: path,
                        });
                    }
                }
            }
        } else {
            pins.pin(session, session.git_root())?;
            options.extend(self.workspace_mounts(session)?);
            if !resolution.plans().is_empty() {
                options.push(ContainerOption::WorkspaceExclusions(
                    resolution.plans().to_vec(),
                ));
            }
            let git_options = self.protected_workspace_options(
                session,
                Path::new(crate::data::workspace::WORKSPACE_GUEST_PATH),
                crate::data::workspace::WorkspaceAccess::from_read_only(self.read_only_workspace),
            )?;
            pins.pin_git_mounts(session, container_overlays(&git_options))?;
            options.extend(git_options);
        }

        // Overlays — agent settings + user-supplied dirs + skills.
        // Prefer the running image's `$HOME` (the actual runtime authority)
        // over what the local `Dockerfile.<agent>` says — the two can diverge
        // when the Dockerfile was changed but the image hasn't been rebuilt
        // yet, in which case mounting at the Dockerfile-derived path silently
        // breaks credential passthrough. An image whose home is unknown is
        // refused (`ImageHomeUnknown`) rather than mounted at a guess.
        let container_home = self.runtime.image_home_dir(&image_tag)?;
        let guest_home = container_home
            .as_deref()
            .unwrap_or(crate::engine::container::DEFAULT_CONTAINER_HOME);
        emit_read_only_workspace_env(&def, guest_home, self.read_only_workspace, &mut options)?;
        // Private writable mounts are definition facts. The generic mount
        // option owns each tempdir through the execution's guest-exit guard;
        // an OverlayEngine-wide TempDir would be shared across launches.
        let mut private_dirs: Vec<(String, std::path::PathBuf)> = Vec::new();
        let host_copy = if run.profile_state.is_none() {
            Some(match &run.host_copy {
                Some(policy) => policy.clone(),
                None => self.overlay_engine.host_copy_policy(
                    &session.effective_config(),
                    agent,
                    &def,
                )?,
            })
        } else {
            None
        };
        if let Some(profile) = &run.profile_state {
            let spec = def
                .profile_state
                .as_ref()
                .ok_or_else(|| EngineError::Config("profile state layout absent".into()))?;
            for root in &spec.roots {
                private_dirs.push((
                    root.home_relative.clone(),
                    profile.run_dir.join(&root.home_relative),
                ));
                if let Some(var) = &root.env_var {
                    options.push(ContainerOption::EnvLiteral(
                        crate::engine::container::options::EnvLiteral {
                            key: var.clone(),
                            value: Path::new(guest_home)
                                .join(&root.home_relative)
                                .display()
                                .to_string(),
                        },
                    ));
                }
            }
            for storage in &def.session_storage_dirs {
                let guest = Path::new(guest_home).join(&storage.home_relative_path);
                if let Some(var) = &storage.env_var {
                    options.push(ContainerOption::EnvLiteral(
                        crate::engine::container::options::EnvLiteral {
                            key: var.clone(),
                            value: guest.display().to_string(),
                        },
                    ));
                }
                if let Some((flag, key)) = &storage.config_override {
                    options.push(ContainerOption::ManagedAgentFlags(vec![
                        flag.clone(),
                        format!("{key}={}", guest.display()),
                    ]));
                }
            }
            options.push(ContainerOption::Name(
                crate::engine::container::options::ContainerName(format!(
                    "awman-profile-{}",
                    profile.execution_id.as_str()
                )),
            ));
            options.push(ContainerOption::Label {
                key: "awman.profile-execution".into(),
                value: profile.execution_id.as_str().into(),
            });
        }
        for storage in def
            .session_storage_dirs
            .iter()
            .filter(|_| run.profile_state.is_none())
        {
            let relative = std::path::Path::new(&storage.home_relative_path);
            if storage.home_relative_path.is_empty()
                || !relative
                    .components()
                    .all(|part| matches!(part, std::path::Component::Normal(_)))
            {
                return Err(EngineError::Config(format!(
                    "invalid session storage path: {}",
                    storage.home_relative_path
                )));
            }
            let guest_path = std::path::Path::new(guest_home).join(relative);
            let dir = tempfile::Builder::new()
                .prefix("awman-session-storage-")
                .tempdir_in(session.env().temp_dir())
                .map_err(|e| EngineError::Other(format!("create session storage: {e}")))?;
            // One-way private copy of host state (opencode-v2's config). Never
            // copied back; the host files are never written.
            if let Some(seed) = &storage.seed_from_home {
                host_settings::SeedRequest {
                    definition: &def,
                    policy: host_copy.as_deref().expect("unprofiled seed"),
                    home: session.env().home_dir().as_ref(),
                    data_home: Some(&crate::data::fs::data_paths::data_home(session.env())?),
                    relative: seed,
                    project: session.project_membership().is_some(),
                    cancelled: &run.staging_cancel,
                }
                .seed(Some(dir.path()))?;
            }
            private_dirs.push((storage.home_relative_path.clone(), dir.path().to_path_buf()));
            options.push(ContainerOption::TemporaryDirectoryMount {
                container_path: guest_path.clone(),
                env_var: storage.env_var.clone(),
                guard: crate::engine::container::options::MountGuard::new_dir(dir),
            });
            if let Some((flag, key)) = &storage.config_override {
                options.push(ContainerOption::ManagedAgentFlags(vec![
                    flag.clone(),
                    format!("{key}={}", guest_path.display()),
                ]));
            }
        }
        // Native plan prerequisites (WI 0070): verify the configuration the
        // plan selection relies on, then stage any private settings patch.
        // Both run before any container exists and never touch host files.
        if let Some(view) = &view {
            crate::engine::container::options::validate_project_sources(
                view.plan(),
                session.env(),
            )?;
            crate::engine::container::options::validate_project_user_overlays(
                &run.directory_overlays,
                session.env(),
                session.working_dir(),
            )?;
        }
        let request = OverlayRequest {
            host_copy,
            cancelled: run.staging_cancel.clone(),
            directories: run.directory_overlays.clone(),
            ssh_directories: run.ssh_directories.clone(),
            include_all_skills: run.include_all_skills,
            named_skills: run.named_skills.clone(),
            agent: Some(agent.clone()),
            yolo: matches!(run.yolo, Some(YoloMode::Enabled)),
            container_home: container_home.clone(),
            context_overlays: run.context_overlays.clone(),
            materialize_credentials: false,
            definition: Some(def.definition()),
        };
        let mut request = request;
        request.materialize_credentials =
            matches!(&credentials.delivery, CredentialDelivery::File(_));
        let crate::engine::overlay::ResolvedOverlays {
            overlays,
            credentials: staged_credentials,
            settings,
            settings_skills,
            mut skill_warnings,
            skill_sources,
            selected_skills,
        } = self.overlay_engine.build_scoped_profile_overlays(
            session,
            &request,
            self.lease_workspace_scope.as_deref(),
            &run.command_mounts,
            run.profile_state.as_ref(),
        )?;
        // Take each skill carrier now, before any later step can fail: if
        // this build fails before a launch owns it, dropping the guard
        // removes the staged copy, so no carrier stays pending.
        let mut skill_guards = std::collections::HashMap::new();
        for spec in &overlays {
            if let Some(guard) = self
                .overlay_engine
                .take_skill_mount_guard(&spec.host_path)?
            {
                skill_guards.insert(spec.host_path.clone(), guard);
            }
        }
        skill_warnings.extend(skill_warnings::repository_warnings(
            session,
            &def,
            view.as_ref(),
            &skill_sources,
            selected_skills.as_deref(),
            run.include_all_skills || !run.named_skills.is_empty(),
        ));
        // Selection and inventory may both encounter one unreadable folder.
        let mut unreadable = std::collections::BTreeSet::new();
        skill_warnings.retain(|warning| {
            warning.kind != crate::data::skill_warning::SkillWarningKind::NotARealDirectory
                || unreadable.insert(warning.subject.path.clone())
        });
        skill_warnings.sort();
        skill_warnings.dedup();
        options.push(ContainerOption::SkillWarnings(skill_warnings));
        if matches!(def.settings_mount, definition::SettingsMount::Claude) {
            options.push(ContainerOption::EnvLiteral(
                crate::engine::container::options::EnvLiteral {
                    key: "CLAUDE_CONFIG_DIR".into(),
                    value: Path::new(guest_home).join(".claude").display().to_string(),
                },
            ));
        }
        if let Some(trust) = def
            .host_settings
            .as_ref()
            .and_then(|spec| spec.trust.as_ref())
        {
            let paths = match &view {
                Some(view) => std::iter::once(view.cwd().to_path_buf())
                    .chain(view.additional_dirs().into_iter().map(|(path, _)| path))
                    .collect(),
                None => vec![Path::new(crate::data::workspace::WORKSPACE_GUEST_PATH).to_path_buf()],
            };
            let roots = settings
                .iter()
                .map(|staged| staged.guard.host_path().to_path_buf())
                .chain(private_dirs.iter().map(|(_, root)| root.clone()))
                .chain(
                    run.profile_state
                        .iter()
                        .map(|profile| profile.run_dir.clone()),
                )
                .collect::<Vec<_>>();
            workspace_trust::stage(trust, Path::new(guest_home), &paths, &overlays, &roots)?;
        }

        // OpenCode 1 now receives a private settings copy too. Validate the
        // exact delivered bytes. Never trust a user mount as that copy.
        if let Some(staged) = settings
            .iter()
            .find(|staged| staged.relative == Path::new(OPENCODE_GLOBAL_CONFIG))
        {
            private_dirs.push((
                OPENCODE_GLOBAL_CONFIG.into(),
                staged.guard.host_path().to_path_buf(),
            ));
        }
        prepare_native_plan(session, &def, run, env_pass, &private_dirs)?;
        options.extend(
            settings_skills
                .into_iter()
                .map(ContainerOption::SettingsSkillMount),
        );
        if let Some(profile) = &run.profile_state {
            if let Some(spec) = &def.profile_state {
                let home = Path::new(guest_home);
                for mount in &overlays {
                    // Canonical Default skill mounts have already passed
                    // confinement and the exact settings/skill overlap check.
                    let default_skill = session.project_membership().is_none()
                        && mount.permission
                            == crate::engine::container::options::OverlayPermission::ReadOnly
                        && def.skills_mount.as_ref().is_some_and(|native| {
                            skill_sources.iter().any(|source| {
                                source.path == mount.host_path
                                    && source.skills.iter().any(|name| {
                                        mount.container_path == home.join(native).join(name)
                                    })
                            })
                        });
                    if default_skill
                        || (skill_guards.contains_key(&mount.host_path)
                            && session.project_membership().is_some()
                            && def
                                .skills_mount
                                .as_ref()
                                .is_some_and(|native| mount.container_path == home.join(native)))
                    {
                        continue;
                    }
                    for root in &spec.roots {
                        let guest = home.join(&root.home_relative);
                        if mount.container_path.starts_with(&guest)
                            || guest.starts_with(&mount.container_path)
                        {
                            let relative = mount.container_path.strip_prefix(&guest).ok();
                            let valid = relative.is_some_and(|relative| {
                                let mut expected = profile.run_dir.join(&root.home_relative);
                                if !relative.as_os_str().is_empty() {
                                    expected.push(relative);
                                }
                                comparable_host_path(&mount.host_path)
                                    == comparable_host_path(&expected)
                            });
                            if !valid {
                                return Err(EngineError::Config("an overlay replaces private profile settings or history; remove the conflicting overlay".into()));
                            }
                        }
                    }
                }
            }
        }
        let sanctioned_mounts = overlays.clone();
        for staged in settings {
            options.push(ContainerOption::RetainMountGuard(staged.guard));
        }
        for spec in overlays {
            if let Some(guard) = skill_guards.remove(&spec.host_path) {
                options.push(ContainerOption::RetainMountGuard(guard));
            }
            options.push(ContainerOption::Overlay(spec));
        }
        for staged in staged_credentials {
            let Some(spec) = crate::engine::auth::keychain::refreshable_spec_for(&staged.agent)
            else {
                continue;
            };
            options.push(ContainerOption::RefreshableCredential(
                RefreshableCredentialDelivery {
                    agent: staged.agent,
                    spec_agent: spec.agent,
                    credential_env_key: spec.credential_env_key,
                    staged_path: staged.path,
                    staged_root: staged.root,
                    initial_fingerprint: staged.fingerprint,
                },
            ));
        }
        // Who leases those credentials, carried explicitly (F-38). Emitted
        // unconditionally when the engine has a factory so the backends never
        // have to consult process-global state to find one.
        if let Some(factory) = self.lease_factory.as_ref() {
            options.push(ContainerOption::CredentialLeaseFactory(factory.clone()));
        }

        // System prompt delivery (context overlays).
        if self.read_only_workspace && view.is_none() {
            // The read-only notice is mandatory. Refuse any launch whose
            // delivery channel cannot reach the agent rather than running it
            // with an uninformed agent.
            let acp = matches!(run.launch_mode, LaunchMode::Acp);
            let needs_context = matches!(
                def.system_prompt_delivery,
                SystemPromptMode::AgentsMd | SystemPromptMode::AddDir { .. }
            );
            if run.system_prompt.is_none()
                || matches!(def.system_prompt_delivery, SystemPromptMode::Unsupported)
                || acp
                || (needs_context && run.context_overlays.is_empty())
            {
                return Err(EngineError::Config(format!(
                    "agent '{}' cannot receive the read-only workspace instructions in \
                     this launch mode (ACP, no system-prompt channel, or no context \
                     directory to carry them); use another agent, add a context \
                     overlay, or launch without --read-only-workspace",
                    def.name
                )));
            }
        }
        if let Some(ref prompt_text) = run.system_prompt {
            if view.is_some()
                && matches!(
                    def.system_prompt_delivery,
                    SystemPromptMode::AgentsMd | SystemPromptMode::AddDir { .. }
                )
            {
                // An execution-private carrier avoids mutating persistent context, and works without context overlays.
                let (guard, _) = write_prompt_temp_dir(prompt_text)?;
                let guest = std::path::PathBuf::from("/awman/prompt");
                options.push(ContainerOption::TemporaryFileMount {
                    host_path: guard.host_path().to_path_buf(),
                    container_path: guest.clone(),
                    guard,
                });
                let flag = match &def.system_prompt_delivery {
                    SystemPromptMode::AddDir { flag } => flag,
                    _ => match &def.additional_dirs {
                        definition::AdditionalDirsMode::Flag(flag) => flag,
                        _ => unreachable!("preflight carrier capability"),
                    },
                };
                options.push(ContainerOption::AgentAddDir {
                    flag: flag.clone(),
                    container_path: guest,
                });
            } else {
                let start = options.len();
                self.emit_system_prompt_options(
                    &def,
                    prompt_text,
                    &run.context_overlays,
                    &mut options,
                )?;
                if view.is_some() {
                    for option in &mut options[start..] {
                        match option {
                            ContainerOption::SystemPromptFile { container_path, .. }
                            | ContainerOption::SystemPromptEnvFile { container_path, .. } => {
                                *container_path = Path::new("/awman/prompt").join(
                                    container_path.file_name().ok_or_else(|| {
                                        EngineError::Config("prompt carrier path missing".into())
                                    })?,
                                );
                            }
                            _ => {}
                        }
                    }
                }
            }
        }

        if let Some(body) = session.inline_work_item() {
            options.push(ContainerOption::Overlay(
                crate::engine::container::options::OverlaySpec {
                    host_path: body.to_path_buf(),
                    container_path: "/awman/work-item.md".into(),
                    permission: crate::engine::container::options::OverlayPermission::ReadOnly,
                },
            ));
        }
        // Default working dir for the agent container.
        if view.is_none() {
            options.push(ContainerOption::WorkingDir(std::path::PathBuf::from(
                "/workspace",
            )));
            pins.pin_git_mounts(session, container_overlays(&options))?;
            check_git_mounts(session, container_overlays(&options))?;
        }
        if view.is_none() && (self.read_only_workspace || self.lease_workspace_scope.is_some()) {
            validate_workspace_mounts(
                &mut options,
                session.git_root(),
                self.read_only_workspace,
                self.lease_workspace_scope.as_deref(),
                session.inline_work_item(),
                &sanctioned_mounts,
            )?;
        }
        // The configuration the guard verified must be what the guest reads:
        // no overlay may replace it (WI 0070).
        verify_plan_config_mounts(
            session,
            &def,
            run,
            Path::new(guest_home),
            &private_dirs,
            &options,
        )?;
        Ok(options)
    }

    /// Resolve credentials at launch time using the runtime's delivery mode.
    /// Prompted sessions and setup audits both use this before option building.
    pub fn resolve_launch_credentials(
        &self,
        auth: &crate::engine::auth::AuthEngine,
        session: &Session,
        agent: &AgentName,
    ) -> Result<AgentCredentials, EngineError> {
        let definition = self.resolve_definition(session, agent)?;
        self.resolve_launch_credentials_for(auth, session, agent, &definition)
    }

    /// Credential policy uses the same definition as options and images.
    pub fn resolve_launch_credentials_for(
        &self,
        auth: &crate::engine::auth::AuthEngine,
        session: &Session,
        agent: &AgentName,
        definition: &ResolvedAgent,
    ) -> Result<AgentCredentials, EngineError> {
        let credentials = auth.resolve_agent_auth_for(session, agent, definition)?;
        // Agent kits retain their env-only delivery; staged files are only
        // supported by container-class runtimes.
        if self.runtime.capabilities().kit_declarative
            && matches!(credentials.delivery, CredentialDelivery::File(_))
        {
            auth.agent_env_credentials(agent)
        } else {
            Ok(credentials)
        }
    }

    /// Cross-paradigm option builder. Maps a single `AgentRunOptions` (the same
    /// flag/config inputs the container path consumes) into the
    /// `ResolvedAgentOptions` variant matching the active runtime's paradigm,
    /// branching on `AgentRuntimeEngine::capabilities()` rather than on concrete
    /// runtime types. Resolved credential env-vars are folded in as the
    /// paradigm-appropriate option so each command no longer hand-builds its own
    /// option list.
    ///
    /// - container-class runtimes → `ResolvedAgentOptions::Container`
    /// - sandbox-class (kit-declarative) runtimes → `ResolvedAgentOptions::Sandbox`
    ///
    /// Credential **values** only ever reach the runtime as `AgentCredentials`;
    /// for the sandbox paradigm they are routed to `sbx secret set` by the dsbx
    /// driver and never written to `session.json`.
    pub fn resolve_agent_options(
        &self,
        session: &Session,
        agent: &AgentName,
        run: &AgentRunOptions,
        credentials: &AgentCredentials,
    ) -> Result<ResolvedAgentOptions, EngineError> {
        let definition = self.resolve_definition(session, agent)?;
        self.resolve_agent_options_for(session, agent, &definition, run, credentials)
    }

    /// [`Self::resolve_agent_options`] for a launch that already admitted
    /// `definition` (WI 0142): the build step (`command::launch::build`)
    /// resolves options from exactly the definition admission judged, so an
    /// edit to the definition file after admission can never combine the
    /// admitted policy with a new definition.
    pub fn resolve_agent_options_for(
        &self,
        session: &Session,
        agent: &AgentName,
        definition: &ResolvedAgent,
        run: &AgentRunOptions,
        credentials: &AgentCredentials,
    ) -> Result<ResolvedAgentOptions, EngineError> {
        // The runtime is the engine's own (F-40b): a caller passing a
        // *different* one than the engine was built with could resolve
        // sandbox options and then build them on a container runtime.
        if self.runtime.capabilities().kit_declarative {
            if !run.secret_env().is_empty() {
                return Err(EngineError::Config(
                    "command secrets require a container runtime".into(),
                ));
            }
            let mut pins = LaunchMountPins::default();
            pins.pin(session, session.git_root())?;
            let mut options = self.build_sandbox_options_for(session, agent, definition, run)?;
            if !credentials.env_vars.is_empty() {
                options.push(SandboxOption::AgentCredentials {
                    env_vars: credentials.env_vars.clone(),
                });
            }
            let mut resolved =
                crate::engine::sandbox::options::ResolvedSandboxOptions::resolve(options);
            resolved.host_env = Some(session.env().clone());
            pins.verify(
                session,
                [(
                    session.git_root(),
                    Path::new(crate::data::workspace::WORKSPACE_GUEST_PATH),
                )],
            )?;
            resolved.mount_guard = Some(crate::data::mount_authority::MountSourceGuard {
                additional: Vec::new(),
                authority: launch_authority(session)?.clone(),
                sources: pins.sources,
            });
            Ok(ResolvedAgentOptions::Sandbox(Box::new(resolved)))
        } else {
            let mut pins = LaunchMountPins::default();
            let mut options = self.build_container_options(
                session,
                agent,
                definition,
                run,
                credentials,
                &mut pins,
            )?;
            if matches!(&credentials.delivery, CredentialDelivery::Env)
                && !credentials.env_vars.is_empty()
            {
                options.push(ContainerOption::AgentCredentials {
                    env_vars: credentials.env_vars.clone(),
                });
            }
            if let Some(channel) = &run.automation_channel {
                options.extend(channel.container_options());
            }
            let mut resolved =
                crate::engine::container::options::ResolvedContainerOptions::resolve_in(
                    options,
                    session.env(),
                )?;
            resolved.validate_read_only_workspace()?;
            resolved.require_protected_git_view(
                self.runtime.protected_git_view(),
                self.runtime.display_name(),
            )?;
            if let Some(view) = &resolved.project_workspace {
                resolved.validate_project_workspace(view)?;
                resolved.mount_guard = Some(view.plan().mount_guard());
            } else {
                pins.verify(
                    session,
                    resolved
                        .overlays
                        .iter()
                        .map(|o| (o.host_path.as_path(), o.container_path.as_path())),
                )?;
                resolved.mount_guard = Some(crate::data::mount_authority::MountSourceGuard {
                    additional: Vec::new(),
                    authority: launch_authority(session)?.clone(),
                    sources: pins.sources,
                });
            }
            Ok(ResolvedAgentOptions::Container(Box::new(resolved)))
        }
    }

    /// Build the `SandboxOption` list for launching an agent under a
    /// sandbox-class runtime. Mirrors `build_options` (same agent definition, same
    /// up-front validation) but emits sandbox-paradigm options: a kit selector
    /// instead of an image ref, a workspace dir instead of arbitrary mounts, and
    /// system prompts delivered through managed guest files or an approved
    /// argv route (sandbox VMs see only the workspace).
    pub fn build_sandbox_options(
        &self,
        session: &Session,
        agent: &AgentName,
        run: &AgentRunOptions,
    ) -> Result<Vec<SandboxOption>, EngineError> {
        let definition = self.resolve_definition(session, agent)?;
        self.build_sandbox_options_for(session, agent, &definition, run)
    }

    /// [`Self::build_sandbox_options`] from an admitted `definition`.
    pub fn build_sandbox_options_for(
        &self,
        session: &Session,
        agent: &AgentName,
        definition: &ResolvedAgent,
        run: &AgentRunOptions,
    ) -> Result<Vec<SandboxOption>, EngineError> {
        let resolution = self.agent_workspace_exclusions(session, agent, run)?;
        self.require_workspace_exclusions(&resolution)?;
        if session.project_membership().is_some() || run.workspace_plan.is_some() {
            return Err(EngineError::UnsupportedOnRuntime {
                runtime: self.runtime.display_name(),
                operation: "project workspace (multiple host mounts)",
            });
        }
        if self.read_only_workspace {
            return Err(read_only_unsupported(self.runtime.display_name()));
        }
        let def = definition.clone();

        // Parity validation with the container path so a sandbox-configured
        // user gets the same up-front errors for unsupported mode
        // combinations. The one asymmetry — ACP is a container-paradigm-only
        // launch mode, so a sandbox launch that clears the `supports_acp`
        // check is still refused as `NotImplemented` (WI 0089) rather than
        // silently launching in the wrong (stdio) mode — lives in
        // `validate_run` behind the `RunParadigm` it is given.
        let yolo_run = with_yolo_disallowed_tools(session, &def, run, RunParadigm::Sandbox)?;
        let run: &AgentRunOptions = &yolo_run;
        def.validate_run(run, RunParadigm::Sandbox)?;
        self.protected_workspace_options(
            session,
            session.git_root(),
            crate::data::workspace::WorkspaceAccess::ReadWrite,
        )?;
        check_workspace_authority(session, session.git_root())?;

        let mut options = vec![
            SandboxOption::AgentId(agent.as_str().to_string()),
            SandboxOption::WorkspaceDir(session.git_root().to_path_buf()),
            SandboxOption::Interactive(!run.non_interactive),
            SandboxOption::ProgramStatus(
                crate::engine::agent_runtime::program_status::ProgramStatusBridgeConfig {
                    enabled: session.effective_config().program_status_enabled(),
                    answer_queries: false,
                },
            ),
        ];

        use sbx_contract::SbxDelivery;
        let route = def
            .sbx_route()
            .expect("validate_run admitted a first-party route");
        if let Some(prompt) = &run.initial_prompt {
            options.push(SandboxOption::SeededPrompt(prompt.clone()));
        }
        if let Some(model) = run.model.as_deref() {
            if route.model == SbxDelivery::Refused {
                return Err(def.sbx_option_refusal("--model"));
            }
            options.push(SandboxOption::Model {
                flag: def.model_flag_for(model)?,
            });
        }
        let plan_delivery = def.native_plan_delivery(run, RunParadigm::Sandbox)?;
        let mode_flags = def.mode_flags(run, RunParadigm::Sandbox)?;
        match route.mode {
            SbxDelivery::ManagedFile => {
                let mode = if matches!(run.plan, Some(PlanMode::Enabled)) {
                    Some("plan")
                } else if matches!(run.yolo, Some(YoloMode::Enabled)) {
                    Some("yolo")
                } else if matches!(
                    run.auto,
                    Some(crate::engine::container::options::AutoMode::Enabled)
                ) {
                    Some("auto")
                } else {
                    None
                };
                if let Some(mode) = mode {
                    options.push(SandboxOption::PermissionMode(mode.into()));
                }
            }
            SbxDelivery::Argv if !mode_flags.is_empty() => {
                options.push(SandboxOption::AgentModeFlags(mode_flags))
            }
            _ => {}
        }
        let mut agent_flags = resolve_agent_flags(session, agent, run);
        // Refuse configured flags before filtering managed tokens: even a
        // seemingly redundant flag has no reviewed published-workload route.
        if !agent_flags.is_empty() && route.agent_flags != SbxDelivery::Argv {
            return Err(def.sbx_option_refusal("agent flags (`--agent-flag` or `agents.flags`)"));
        }
        if route.agent_flags == SbxDelivery::Argv {
            let managed = def.entrypoint_managed_flags(run.non_interactive);
            agent_flags.retain(|flag| !managed.contains(flag));
            let agent_flags =
                def.reconcile_agent_flags_for_plan(run, agent_flags, agent_flags_origin(run))?;
            if !agent_flags.is_empty() {
                options.push(SandboxOption::AgentFlags(agent_flags));
            }
        }

        if run.structured_output && run.non_interactive && def.output_format.is_structured() {
            options.push(SandboxOption::UnsupportedNote(format!(
                "structured output ({}) cannot be delivered under the sandbox runtime; continuing with text output",
                def.output_format,
            )));
        }

        // Tool allow/deny lists.
        if !run.allowed_tools.is_empty() {
            options.push(SandboxOption::AllowedTools(run.allowed_tools.clone()));
        }
        if !run.disallowed_tools.is_empty() {
            options.push(SandboxOption::DisallowedTools(run.disallowed_tools.clone()));
        }

        // Only non-credential environment reaches the agent session. The
        // runtime registers provider credentials through sandbox-scoped secrets.
        let env_pass = plan_env_passthrough(&def, run)?;
        // The Plan-profile guard verifies what the sandbox VM is given: the
        // workspace and the passed environment. No host-global configuration
        // directory reaches the VM, so none is inspected (WI 0070).
        if let Some(delivery) = &plan_delivery {
            verify_plan_config(
                session,
                &def,
                run,
                &env_pass,
                None,
                delivery.settings.is_some(),
            )?;
        }
        for name in &env_pass {
            options.push(SandboxOption::EnvPassthrough(EnvVar(name.clone())));
        }

        // Per-agent static env vars (mirrors the container path).
        for (key, value) in &def.static_env {
            options.push(SandboxOption::EnvLiteral(EnvLiteral {
                key: key.clone(),
                value: value.clone(),
            }));
        }
        // Workflow identity values remain non-secret session environment.
        for (key, value) in grant_env_values(run) {
            options.push(SandboxOption::EnvLiteral(EnvLiteral { key, value }));
        }

        if run.allow_docker {
            return Err(def.sbx_option_refusal("docker()"));
        }
        if !run.directory_overlays.is_empty()
            || !run.ssh_directories.is_empty()
            || !run.command_mounts.is_empty()
        {
            return Err(def.sbx_option_refusal("directory overlays or command mounts"));
        }
        if run.include_all_skills || !run.named_skills.is_empty() {
            options.push(SandboxOption::UnsupportedNote(
                "skill mounts (--include-all-skills / skill(...) overlays) are not \
                 supported under the sandbox runtime; continuing without them"
                    .into(),
            ));
        }
        if !run.context_overlays.is_empty() {
            // LaunchPolicy automatically adds repo context for a staged repo.
            // That default still supplies rendered text; explicit directory
            // mounts have no supported SBX delivery and must be refused.
            let default_repo_context = matches!(
                session.repo_context(),
                crate::data::session::RepoContextBinding::Staged(_)
            ) && run
                .context_overlays
                .iter()
                .all(|overlay| overlay.scope == crate::data::config::overlays::ContextScope::Repo);
            if !default_repo_context {
                return Err(def.sbx_option_refusal("context directory mounts"));
            }
            options.push(SandboxOption::UnsupportedNote(
                "the default staged repository context directory cannot be mounted on Docker Sandboxes; rendered context text is delivered, but /awman/context/repo is unavailable".into(),
            ));
        }

        // The runtime renders managed context files or an approved argv tail.
        if let Some(ref prompt_text) = run.system_prompt {
            emit_sandbox_system_prompt_options(&def, prompt_text, &mut options);
        }

        Ok(options)
    }

    /// How a named-project launch of `def` in `launch_mode` delivers the
    /// rendered project context, or the typed refusal when it cannot.
    ///
    /// A declared system-prompt delivery is used as declared and must be
    /// valid for the transport. A **custom** definition with no
    /// system-prompt declaration falls back to the launch's first prompt
    /// ([`ProjectPromptChannel::InitialPrompt`], WI 0142 §3a): the context
    /// is prepended once to the interactive seed, the headless task or the
    /// ACP first prompt. A first-party adapter with no delivery keeps its
    /// refusal; nothing here invents a provider flag.
    pub fn project_prompt_channel(
        def: &AgentDefinition,
        launch_mode: LaunchMode,
    ) -> Result<definition::ProjectPromptChannel, EngineError> {
        use definition::ProjectPromptChannel as Channel;
        let fail = |reason: &str| EngineError::ProjectPromptUndeliverable {
            agent: def.name.clone(),
            reason: reason.into(),
        };
        if launch_mode == LaunchMode::Acp && !def.supports_acp {
            return Err(fail("agent adapter has no supported ACP launch channel"));
        }
        match &def.system_prompt_delivery {
            SystemPromptMode::Unsupported if def.is_custom() => Ok(Channel::InitialPrompt),
            SystemPromptMode::Unsupported => Err(fail("definition has no system-prompt delivery")),
            SystemPromptMode::Append
            | SystemPromptMode::AppendInline { .. }
            | SystemPromptMode::Replace
            | SystemPromptMode::AddDir { .. }
                if launch_mode == LaunchMode::Acp =>
            {
                Err(fail("ACP cannot deliver argv system-prompt flags"))
            }
            SystemPromptMode::AgentsMd
                if launch_mode == LaunchMode::Acp
                    || !matches!(def.additional_dirs, definition::AdditionalDirsMode::Flag(_)) =>
            {
                Err(fail(
                    "AGENTS.md carrier directory has no supported instruction discovery mechanism",
                ))
            }
            _ => Ok(Channel::SystemPrompt),
        }
    }

    /// Whether `def` can receive a named project's context in `launch_mode`.
    pub fn project_prompt_deliverable(
        def: &AgentDefinition,
        launch_mode: LaunchMode,
    ) -> Result<(), EngineError> {
        Self::project_prompt_channel(def, launch_mode).map(|_| ())
    }

    /// Every named-project capability of `def` for `view`, in the order a
    /// user can act on them: the definition's own opt-out
    /// (`workspace.projects = false`, refused for every named project, a
    /// single-repository one included), then context delivery, then access
    /// to the additional mounted directories. Pure; admission runs it before
    /// anything is prepared and the option builder runs it again.
    pub fn preflight_project_definition(
        view: &crate::data::project::ProjectLaunchView,
        def: &AgentDefinition,
        mode: LaunchMode,
    ) -> Result<(), EngineError> {
        if !def.projects {
            return Err(EngineError::AgentProjectsDisabled {
                agent: def.name.clone(),
                definition: match &def.origin {
                    definition::AgentOrigin::Custom { path, .. } => path.display().to_string(),
                    definition::AgentOrigin::FirstParty => def.name.clone(),
                },
            });
        }
        Self::project_prompt_deliverable(def, mode)?;
        if !view.additional_dirs().is_empty()
            && (matches!(
                def.additional_dirs,
                definition::AdditionalDirsMode::Unsupported
            ) || (mode == LaunchMode::Acp && !def.acp_additional_dirs))
        {
            return Err(EngineError::ProjectAgentDirsUnsupported {
                agent: def.name.clone(),
            });
        }
        // Render the project section now, so an unrenderable value (an
        // over-long path, an unsafe character) refuses before any image is
        // prepared rather than in the option builder.
        crate::engine::context_prompt::ProjectPromptSection::for_plan(view)?;
        Ok(())
    }

    /// The project view of a launch, as the option builder mounts and
    /// describes it. `None` outside a named project.
    ///
    /// The view names the effective recipe
    /// (`<setup guest>/.awman/Dockerfile.<agent>`) for every image source.
    /// A custom definition's companion Dockerfile is only the approved
    /// source the recipe is rendered from: its host path (possibly in the
    /// global definition directory, which is never mounted) must not reach
    /// a mount or the prompt.
    fn project_view_for(
        &self,
        session: &Session,
        agent: &AgentName,
        run: &AgentRunOptions,
    ) -> Result<Option<crate::data::project::ProjectLaunchView>, EngineError> {
        self.project_launch_view(session, agent, run)
    }

    /// The rendered project context this launch must put in front of its
    /// first prompt, when `definition` uses the
    /// [`ProjectPromptChannel::InitialPrompt`] fallback; `None` for a
    /// Default session, a declared system-prompt delivery, or a native
    /// resume (that conversation received the context when it began, and a
    /// resume has no first prompt of its own).
    ///
    /// The option builder composes it into `run.initial_prompt` itself. A
    /// transport that sends the first turn out of band (ACP's first
    /// `session/prompt`, interactive automation's guarded injection) sets
    /// [`AgentRunOptions::first_prompt_out_of_band`] and takes the text from
    /// here, so every channel renders the same context from the same view.
    ///
    /// [`ProjectPromptChannel::InitialPrompt`]: definition::ProjectPromptChannel::InitialPrompt
    pub fn project_first_prompt_context(
        &self,
        session: &Session,
        agent: &AgentName,
        definition: &ResolvedAgent,
        run: &AgentRunOptions,
    ) -> Result<Option<String>, EngineError> {
        let Some(view) = self.project_view_for(session, agent, run)? else {
            return Ok(None);
        };
        Self::first_prompt_context(&view, definition, run)
    }

    fn first_prompt_context(
        view: &crate::data::project::ProjectLaunchView,
        def: &AgentDefinition,
        run: &AgentRunOptions,
    ) -> Result<Option<String>, EngineError> {
        if Self::project_prompt_channel(def, run.launch_mode)?
            != definition::ProjectPromptChannel::InitialPrompt
            || run.native_session.is_some()
        {
            return Ok(None);
        }
        let section = crate::engine::context_prompt::ProjectPromptSection::for_plan(view)?;
        Ok(Some(crate::engine::context_prompt::with_project_section(
            &section,
            run.system_prompt.clone(),
        )))
    }

    fn project_launch_view(
        &self,
        session: &Session,
        agent: &AgentName,
        run: &AgentRunOptions,
    ) -> Result<Option<crate::data::project::ProjectLaunchView>, EngineError> {
        match (
            session.project_membership(),
            session.project(),
            run.workspace_plan.as_ref(),
        ) {
            (None, None, None) => {
                if run.working_dir_override.is_some() {
                    return Err(EngineError::Config(
                        "cwd override requires a project plan".into(),
                    ));
                }
                Ok(None)
            }
            (Some(membership), Some(pin), Some(plan)) => {
                if &pin.membership() != membership
                    || plan.pin() != pin
                    || session.effective_config().project_revision() != Some(plan.config_revision())
                    || session.effective_config().setup_source() != Some(plan.setup_source())
                    || session.setup_root() != pin.setup_root
                {
                    return Err(EngineError::Config(
                        "project launch plan differs from session pin".into(),
                    ));
                }
                if !self.runtime.capabilities().project_workspace() {
                    return Err(EngineError::UnsupportedOnRuntime {
                        runtime: self.runtime.display_name(),
                        operation: "project workspace (multiple host mounts)",
                    });
                }
                if matches!(run.plan, Some(PlanMode::Enabled)) && !plan.access().is_read_only() {
                    return Err(EngineError::Config(
                        "planning a named project requires a read-only project launch plan".into(),
                    ));
                }
                if self.read_only_workspace != plan.access().is_read_only() {
                    return Err(EngineError::Config(
                        "project plan access differs from engine workspace policy".into(),
                    ));
                }
                let cwd = run
                    .working_dir_override
                    .as_deref()
                    .unwrap_or(plan.primary_cwd());
                let view = crate::data::project::ProjectLaunchView::new(
                    Arc::clone(plan),
                    agent.as_str(),
                    cwd,
                    plan.access(),
                )
                .map_err(|e| EngineError::Config(e.to_string()))?;
                view.verify_sources()
                    .map_err(|e| EngineError::Config(e.to_string()))?;
                Ok(Some(view))
            }
            (None, _, Some(_)) => Err(EngineError::Config(
                "project plan supplied for Default session".into(),
            )),
            _ => Err(EngineError::ProjectPlanMissing),
        }
    }

    fn emit_system_prompt_options(
        &self,
        def: &AgentDefinition,
        prompt_text: &str,
        context_overlays: &[ContextOverlay],
        options: &mut Vec<ContainerOption>,
    ) -> Result<(), EngineError> {
        match &def.system_prompt_delivery {
            SystemPromptMode::Append => {
                let flag = def
                    .system_prompt_flag
                    .as_deref()
                    .unwrap_or("--append-system-prompt-file");
                let (guard, container_path) = write_prompt_temp_file(prompt_text)?;
                options.push(ContainerOption::SystemPromptFile {
                    host_path: guard.host_path().to_path_buf(),
                    container_path,
                    flag: flag.to_string(),
                    guard,
                });
            }
            SystemPromptMode::AppendInline { key } => {
                let flag = def.system_prompt_flag.as_deref().unwrap_or("--config");
                options.push(ContainerOption::SystemPromptInline {
                    flag: flag.to_string(),
                    text: format!("{key}={prompt_text}"),
                });
            }
            SystemPromptMode::Replace => {
                let flag = def.system_prompt_flag.as_deref().unwrap_or("--system");
                let preamble = format!(
                    "You are {}, an AI coding assistant. Use your full capabilities \
                     and all available tools to complete the task.\n\n",
                    def.name
                );
                options.push(ContainerOption::SystemPromptInline {
                    flag: flag.to_string(),
                    text: format!("{preamble}{prompt_text}"),
                });
            }
            SystemPromptMode::AgentsMd => {
                for ctx in context_overlays {
                    plant_agents_md(&ctx.host_path, prompt_text);
                }
            }
            SystemPromptMode::EnvFile { var } => {
                let (guard, container_path) = write_prompt_temp_file(prompt_text)?;
                options.push(ContainerOption::SystemPromptEnvFile {
                    env_var: var.to_string(),
                    host_path: guard.host_path().to_path_buf(),
                    container_path,
                    guard,
                });
            }
            SystemPromptMode::EnvDir { var } => {
                let (guard, container_path) = write_prompt_temp_dir(prompt_text)?;
                options.push(ContainerOption::SystemPromptEnvFile {
                    env_var: var.to_string(),
                    host_path: guard.host_path().to_path_buf(),
                    container_path,
                    guard,
                });
            }
            SystemPromptMode::AddDir { flag } => {
                for ctx in context_overlays {
                    plant_agents_md(&ctx.host_path, prompt_text);
                    options.push(ContainerOption::AgentAddDir {
                        flag: flag.to_string(),
                        container_path: ctx.container_path.clone(),
                    });
                }
            }
            SystemPromptMode::Unsupported => {
                // The user-facing warning is emitted in `resolve_context_overlays`
                // (it has access to a UserMessageSink); here we just skip emitting
                // any system-prompt option.
            }
        }
        Ok(())
    }
}

/// Write the system prompt text to a temp file and return its guard and the
/// path it is mounted at. The guard travels with the launch's options, so the
/// file lives as long as that launch and no longer.
fn write_prompt_temp_file(
    text: &str,
) -> Result<
    (
        crate::engine::container::options::PromptFileGuard,
        std::path::PathBuf,
    ),
    EngineError,
> {
    use std::io::Write as _;
    let mut tmp = tempfile::Builder::new()
        .prefix("awman-ctx-prompt-")
        .suffix(".md")
        .tempfile()
        .map_err(|e| EngineError::io(std::path::PathBuf::from("/tmp"), e))?;
    tmp.write_all(text.as_bytes())
        .map_err(|e| EngineError::io(tmp.path(), e))?;
    let container_path =
        std::path::PathBuf::from("/tmp").join(tmp.path().file_name().unwrap_or_default());
    Ok((
        crate::engine::container::options::PromptFileGuard::new(tmp),
        container_path,
    ))
}

fn write_prompt_temp_dir(
    text: &str,
) -> Result<
    (
        crate::engine::container::options::PromptFileGuard,
        std::path::PathBuf,
    ),
    EngineError,
> {
    let dir = tempfile::Builder::new()
        .prefix("awman-ctx-instructions-")
        .tempdir()
        .map_err(|e| EngineError::io(std::path::PathBuf::from("/tmp"), e))?;
    let file = dir.path().join("AGENTS.md");
    std::fs::write(&file, text).map_err(|e| EngineError::io(&file, e))?;
    let container_path =
        std::path::PathBuf::from("/tmp").join(dir.path().file_name().unwrap_or_default());
    Ok((
        crate::engine::container::options::PromptFileGuard::new_dir(dir),
        container_path,
    ))
}

/// Deliver context through the matrix's managed file or argv route.
fn emit_sandbox_system_prompt_options(
    def: &AgentDefinition,
    prompt_text: &str,
    options: &mut Vec<SandboxOption>,
) {
    use sbx_contract::SbxDelivery;
    match def.sbx_route().map(|r| r.system_prompt) {
        Some(SbxDelivery::ManagedFile) => options.push(SandboxOption::SystemPromptInline {
            flag: String::new(), text: prompt_text.into(),
        }),
        Some(SbxDelivery::Argv) => options.push(SandboxOption::SystemPromptInline {
            flag: "--system".into(), text: prompt_text.into(),
        }),
        Some(SbxDelivery::NotedOnly) => options.push(SandboxOption::UnsupportedNote(format!(
            "system prompt cannot be delivered to '{}' on Docker Sandboxes; continuing without this context", def.name
        ))),
        _ => {}
    }
}

/// Write `AGENTS.md` into a context dir, skipping the write when the existing
/// content already matches. Logs (and silently moves on) when the write fails
/// e.g. because the host directory is read-only.
fn plant_agents_md(host_dir: &std::path::Path, prompt_text: &str) {
    use std::io::Write;
    let agents_md = host_dir.join("AGENTS.md");
    // The context directory is agent-writable, so an existing `AGENTS.md` may be
    // a symlink or hardlink into the checkout. Never read-through or truncate it:
    // keep a plain single-link file only when its content already matches,
    // otherwise drop the directory entry (which leaves any link target
    // untouched) and create a fresh inode with `create_new` (O_EXCL, which does
    // not follow a symlink raced into place).
    if let Ok(meta) = std::fs::symlink_metadata(&agents_md) {
        if meta.file_type().is_file() && !has_extra_links(&meta) {
            if let Ok(existing) = std::fs::read_to_string(&agents_md) {
                if existing == prompt_text {
                    return;
                }
            }
        }
        if let Err(e) = std::fs::remove_file(&agents_md) {
            tracing::warn!(path = %agents_md.display(), error = %e,
                "context overlay: failed to replace AGENTS.md; skipping");
            return;
        }
    }
    let result = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&agents_md)
        .and_then(|mut f| f.write_all(prompt_text.as_bytes()));
    if let Err(e) = result {
        tracing::warn!(
            path = %agents_md.display(),
            error = %e,
            "context overlay: failed to plant AGENTS.md (host dir read-only?); \
             agent will not be automatically notified about the context directory"
        );
    }
}

#[cfg(unix)]
fn has_extra_links(meta: &std::fs::Metadata) -> bool {
    use std::os::unix::fs::MetadataExt;
    meta.nlink() > 1
}

#[cfg(not(unix))]
fn has_extra_links(_meta: &std::fs::Metadata) -> bool {
    false
}

#[cfg(test)]
mod workspace_access_tests {
    use super::*;
    use awman_test_support::{TestCase, TestSandbox};

    fn session(sandbox: &TestSandbox) -> Session {
        Session::open_at_directory_root(
            sandbox.work(),
            crate::data::session::SessionOpenOptions {
                env: Some(crate::data::config::env::EnvSnapshot::from_full_env(
                    sandbox
                        .env()
                        .iter()
                        .map(|(k, v)| {
                            (
                                k.to_string_lossy().into_owned(),
                                v.to_string_lossy().into_owned(),
                            )
                        })
                        .collect(),
                )),
                ..Default::default()
            },
        )
        .unwrap()
    }

    #[test]
    fn only_opencode_major_probes_gate_launch() {
        let sandbox = TestSandbox::for_test(TestCase::component(
            "engine::agent::workspace_access_tests::only_opencode_major_probes_gate_launch",
        ));
        let session = session(&sandbox);
        let runtime = Arc::new(image_freshness::test_runtime::BuildRuntime::default());
        let engine = AgentEngine::new(
            Arc::new(OverlayEngine::new(&session).unwrap()),
            runtime.clone(),
        );
        for agent in ["opencode", "opencode-v2"] {
            let def = first_party::first_party(agent).unwrap();
            assert!(engine.check_agent_cli(&def, "fixture").is_ok());
        }
        for (version, v1_ok, v2_ok) in [
            ("1.999.999", true, false),
            ("2.999.999", false, true),
            ("nightly", true, true),
            ("", true, true),
        ] {
            *runtime.cli_version_line.lock().unwrap() = Some(version.into());
            for (agent, expected) in [("opencode", v1_ok), ("opencode-v2", v2_ok)] {
                assert_eq!(
                    engine
                        .check_agent_cli(&first_party::first_party(agent).unwrap(), "fixture")
                        .is_ok(),
                    expected
                );
            }
        }
        let def = first_party::first_party("cursor").unwrap();
        engine.check_agent_cli(&def, "fixture").unwrap();
        *runtime.cli_version_line.lock().unwrap() = Some("2025.01.01-aaaaaaa".into());
        engine.check_agent_cli(&def, "fixture").unwrap();
        *runtime.cli_version_line.lock().unwrap() = Some("2026.11.17-f532c45".into());
        engine.check_agent_cli(&def, "fixture").unwrap();
    }

    #[test]
    fn read_only_workspace_spec_adds_tmpfs_and_preserves_lease_scratch() {
        let sandbox = TestSandbox::for_test(TestCase::component("engine::agent::workspace_access_tests::read_only_workspace_spec_adds_tmpfs_and_preserves_lease_scratch"));
        let session = session(&sandbox);
        let engine = AgentEngine::new(
            Arc::new(OverlayEngine::new(&session).unwrap()),
            Arc::new(crate::engine::container::ContainerRuntime::docker_in(
                session.env().clone(),
            )),
        );
        let writable = engine.workspace_mounts(&session).unwrap();
        assert!(!writable
            .iter()
            .any(|o| matches!(o, ContainerOption::Tmpfs(_))));
        let engine = engine.with_read_only_workspace(true);
        let options = engine.workspace_mounts(&session).unwrap();
        assert!(options
            .iter()
            .any(|o| matches!(o, ContainerOption::Tmpfs(p) if p == Path::new("/tmp"))));
        assert!(options.iter().any(|o| matches!(o, ContainerOption::TemporaryDirectoryMount { container_path, env_var, .. } if container_path == Path::new(READ_ONLY_SCRATCH_PATH) && env_var.as_deref() == Some(READ_ONLY_SCRATCH_ENV))));
        let resolved =
            crate::engine::container::options::ResolvedContainerOptions::resolve(options).unwrap();
        assert!(resolved.read_only_workspace);
        resolved.validate_read_only_workspace().unwrap();
        let run = AgentRunOptions {
            allow_docker: true,
            ..Default::default()
        };
        assert!(engine
            .build_options(&session, &AgentName::new("claude").unwrap(), &run)
            .unwrap_err()
            .to_string()
            .contains("host Docker daemon"));
    }

    #[test]
    fn granted_identity_wins_over_explicit_env_and_is_redacted_in_output() {
        let sandbox = TestSandbox::for_test(TestCase::component("engine::agent::workspace_access_tests::granted_identity_wins_over_explicit_env_and_is_redacted_in_output"));
        let session = session(&sandbox);
        let engine = AgentEngine::new(
            Arc::new(OverlayEngine::new(&session).unwrap()),
            Arc::new(crate::engine::container::ContainerRuntime::docker_in(
                session.env().clone(),
            )),
        );
        let run = AgentRunOptions {
            grant_env: vec![
                ("GIT_AUTHOR_NAME".into(), "Review Canary".into()),
                ("GIT_COMMITTER_NAME".into(), "Review Canary".into()),
                ("NOT=VALID".into(), "x".into()),
            ],
            // An explicit overlay of a granted name (set or unset on this
            // worker) neither erases nor replaces the grant.
            env_passthrough: Some(vec!["GIT_AUTHOR_NAME".into(), "OTHER_VAR".into()]),
            ..Default::default()
        };
        let options = engine
            .build_options(&session, &AgentName::new("claude").unwrap(), &run)
            .unwrap();
        assert!(!options.iter().any(
            |o| matches!(o, ContainerOption::EnvPassthrough(EnvVar(name)) if name.starts_with("GIT_"))
        ));
        assert!(options.iter().any(
            |o| matches!(o, ContainerOption::EnvPassthrough(EnvVar(name)) if name == "OTHER_VAR")
        ));
        let mut granted: Vec<_> = options
            .iter()
            .filter_map(|o| match o {
                ContainerOption::EnvOverride { key, value } => {
                    Some((key.clone(), value.expose().to_string()))
                }
                _ => None,
            })
            .collect();
        granted.sort();
        assert_eq!(
            granted,
            [
                ("GIT_AUTHOR_NAME".to_string(), "Review Canary".to_string()),
                (
                    "GIT_COMMITTER_NAME".to_string(),
                    "Review Canary".to_string()
                ),
            ]
        );
        assert!(!options
            .iter()
            .any(|o| matches!(o, ContainerOption::EnvLiteral(l) if l.key.starts_with("GIT_"))));
        let resolved =
            crate::engine::container::options::ResolvedContainerOptions::resolve(options).unwrap();
        assert!(!resolved
            .output_redaction
            .redact("author=Review Canary")
            .contains("Review Canary"));
    }
    #[test]
    fn cache_redirects_use_effective_home_and_respect_explicit_env() {
        let mut def = first_party::first_party("claude").unwrap();
        def.read_only_workspace_redirects
            .push(ReadOnlyWorkspaceRedirect {
                env_var: "AGENT_STATE_DIR".into(),
                home_relative_path: ".agent/state".into(),
            });
        let mut options = vec![ContainerOption::EnvPassthrough(EnvVar(
            "XDG_CACHE_HOME".into(),
        ))];
        let before = options.clone();
        emit_read_only_workspace_env(&def, "/home/agent", false, &mut options).unwrap();
        assert_eq!(options, before);
        emit_read_only_workspace_env(&def, "/home/agent", true, &mut options).unwrap();
        assert!(!options
            .iter()
            .any(|o| matches!(o, ContainerOption::EnvLiteral(v) if v.key == "XDG_CACHE_HOME")));
        assert!(options.contains(&ContainerOption::EnvLiteral(EnvLiteral {
            key: "XDG_STATE_HOME".into(),
            value: "/home/agent/.local/state".into()
        })));
        assert!(options.contains(&ContainerOption::EnvLiteral(EnvLiteral {
            key: "TMPDIR".into(),
            value: "/tmp".into()
        })));
        assert!(options.contains(&ContainerOption::EnvLiteral(EnvLiteral {
            key: "AGENT_STATE_DIR".into(),
            value: "/home/agent/.agent/state".into()
        })));
        def.read_only_workspace_redirects[0].home_relative_path = "../workspace".into();
        assert!(emit_read_only_workspace_env(&def, "/home/agent", true, &mut Vec::new()).is_err());
        assert!(emit_read_only_workspace_env(&def, "/workspace", true, &mut Vec::new()).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn plant_agents_md_never_writes_through_links() {
        let sandbox = TestSandbox::for_test(TestCase::component(
            "engine::agent::workspace_access_tests::plant_agents_md_never_writes_through_links",
        ));
        let ctx = sandbox.tmp().join("ctx");
        std::fs::create_dir_all(&ctx).unwrap();
        let sentinel = sandbox.work().join("tracked.txt");
        std::fs::write(&sentinel, "keep").unwrap();
        let agents = ctx.join("AGENTS.md");

        std::os::unix::fs::symlink(&sentinel, &agents).unwrap();
        super::plant_agents_md(&ctx, "instructions");
        assert_eq!(std::fs::read_to_string(&sentinel).unwrap(), "keep");
        assert_eq!(std::fs::read_to_string(&agents).unwrap(), "instructions");

        std::fs::remove_file(&agents).unwrap();
        std::fs::hard_link(&sentinel, &agents).unwrap();
        super::plant_agents_md(&ctx, "instructions");
        assert_eq!(std::fs::read_to_string(&sentinel).unwrap(), "keep");
        assert_eq!(std::fs::read_to_string(&agents).unwrap(), "instructions");
    }
}

#[cfg(test)]
mod native_plan_option_tests {
    //! WI 0070: what the production option builders emit for `--plan`,
    //! `--read-only-workspace` and both, independently.
    use super::*;
    use awman_test_support::{TestCase, TestSandbox};

    fn sandbox(name: &str) -> TestSandbox {
        let id: &'static str =
            Box::leak(format!("engine::agent::native_plan_option_tests::{name}").into_boxed_str());
        TestSandbox::for_test(TestCase::component(id))
    }

    fn session(sandbox: &TestSandbox) -> Session {
        Session::open_at_directory_root(
            sandbox.work(),
            crate::data::session::SessionOpenOptions {
                env: Some(crate::data::config::env::EnvSnapshot::from_full_env(
                    sandbox
                        .env()
                        .iter()
                        .map(|(k, v)| {
                            (
                                k.to_string_lossy().into_owned(),
                                v.to_string_lossy().into_owned(),
                            )
                        })
                        .collect(),
                )),
                ..Default::default()
            },
        )
        .unwrap()
    }

    fn engine(session: &Session) -> AgentEngine {
        AgentEngine::new(
            Arc::new(OverlayEngine::new(session).unwrap()),
            Arc::new(image_freshness::test_runtime::BuildRuntime::default()),
        )
    }

    fn plan(headless: bool) -> AgentRunOptions {
        AgentRunOptions {
            plan: Some(PlanMode::Enabled),
            non_interactive: headless,
            initial_prompt: Some("look".into()),
            system_prompt: Some("context".into()),
            ..Default::default()
        }
    }

    fn agent(name: &str) -> AgentName {
        AgentName::new(name).unwrap()
    }

    fn mode_flags(options: &[ContainerOption]) -> Vec<String> {
        options
            .iter()
            .filter_map(|o| match o {
                ContainerOption::AgentModeFlags(f) => Some(f.clone()),
                _ => None,
            })
            .flatten()
            .collect()
    }

    fn read_only_traces(options: &[ContainerOption]) -> Vec<String> {
        let mut traces = Vec::new();
        for option in options {
            match option {
                ContainerOption::Tmpfs(p) => traces.push(format!("tmpfs {}", p.display())),
                ContainerOption::ReadOnlyWorkspace(true) => traces.push("read-only".into()),
                ContainerOption::TemporaryDirectoryMount { container_path, .. }
                    if container_path == Path::new(READ_ONLY_SCRATCH_PATH) =>
                {
                    traces.push("scratch".into())
                }
                ContainerOption::EnvLiteral(v)
                    if ["XDG_CACHE_HOME", "XDG_STATE_HOME", "TMPDIR"].contains(&v.key.as_str()) =>
                {
                    traces.push(v.key.clone())
                }
                _ => {}
            }
        }
        traces
    }

    #[test]
    fn plan_only_adds_native_argv_and_no_mount_restriction() {
        let sb = sandbox("plan_only_adds_native_argv_and_no_mount_restriction");
        let session = session(&sb);
        let options = engine(&session)
            .build_options(&session, &agent("claude"), &plan(false))
            .unwrap();
        assert_eq!(mode_flags(&options), ["--permission-mode", "plan"]);
        assert!(
            read_only_traces(&options).is_empty(),
            "{:?}",
            read_only_traces(&options)
        );
    }

    #[test]
    fn read_only_only_adds_mount_restriction_and_no_plan_tokens() {
        let sb = sandbox("read_only_only_adds_mount_restriction_and_no_plan_tokens");
        let session = session(&sb);
        let mut run = plan(false);
        run.plan = None;
        let engine = engine(&session).with_read_only_workspace(true);
        for name in ["claude", "codex"] {
            let options = engine.build_options(&session, &agent(name), &run).unwrap();
            assert!(
                mode_flags(&options).is_empty(),
                "{name}: {:?}",
                mode_flags(&options)
            );
            let traces = read_only_traces(&options);
            assert!(
                traces.contains(&"scratch".to_string()),
                "{name}: {traces:?}"
            );
            assert!(traces.contains(&"TMPDIR".to_string()), "{name}: {traces:?}");
        }
        // Both: plan tokens and the read-only mount, each from its own input.
        let both = engine
            .build_options(&session, &agent("codex"), &plan(false))
            .unwrap();
        assert_eq!(mode_flags(&both), ["--sandbox", "read-only"]);
        assert!(read_only_traces(&both).contains(&"scratch".to_string()));
    }

    #[test]
    #[cfg(unix)] // secure session config copying is unix-only
    fn opencode_v2_tui_plan_patches_only_its_private_config_copy() {
        let sb = sandbox("opencode_v2_tui_plan_patches_only_its_private_config_copy");
        let host_config = sb.home().join(".config/opencode");
        std::fs::create_dir_all(&host_config).unwrap();
        let host_text = "{ // mine\n \"default_agent\": \"build\", \"theme\": \"dark\" }";
        std::fs::write(host_config.join("opencode.jsonc"), host_text).unwrap();
        let session = session(&sb);
        let options = engine(&session)
            .build_options(&session, &agent("opencode-v2"), &plan(false))
            .unwrap();
        assert!(
            mode_flags(&options).is_empty(),
            "the full TUI takes no plan argv"
        );
        let private = options
            .iter()
            .find_map(|o| match o {
                ContainerOption::TemporaryDirectoryMount {
                    container_path,
                    guard,
                    ..
                } if container_path.ends_with(".config/opencode") => {
                    Some(guard.host_path().to_path_buf())
                }
                _ => None,
            })
            .expect("private config copy");
        assert!(!private.starts_with(sb.home()), "never the host directory");
        let patched: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(private.join("opencode.jsonc")).unwrap())
                .unwrap();
        assert_eq!(patched["default_agent"], "plan");
        assert_eq!(patched["theme"], "dark");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(private.join("opencode.jsonc"))
                .unwrap()
                .permissions()
                .mode();
            assert_eq!(mode & 0o077, 0, "private file");
        }
        assert_eq!(
            std::fs::read_to_string(host_config.join("opencode.jsonc")).unwrap(),
            host_text
        );

        // Headless uses argv and writes no patch.
        let headless = engine(&session)
            .build_options(&session, &agent("opencode-v2"), &plan(true))
            .unwrap();
        assert_eq!(mode_flags(&headless), ["--agent", "plan"]);
    }

    #[test]
    fn a_redefined_plan_agent_or_outranking_default_fails_before_any_container() {
        let sb = sandbox("a_redefined_plan_agent_or_outranking_default_fails_before_any_container");
        let session = session(&sb);
        std::fs::write(
            session.git_root().join("opencode.json"),
            "{\"agent\": {\"plan\": {\"permission\": {\"edit\": \"allow\"}}}}",
        )
        .unwrap();
        for name in ["opencode", "opencode-v2"] {
            let err = engine(&session)
                .build_options(&session, &agent(name), &plan(true))
                .unwrap_err();
            assert!(
                matches!(
                    err,
                    EngineError::AgentModeConflict {
                        origin: "settings",
                        ..
                    }
                ),
                "{name}: {err:?}"
            );
        }
        std::fs::write(
            session.git_root().join("opencode.json"),
            "{\"default_agent\": \"build\"}",
        )
        .unwrap();
        assert!(matches!(
            engine(&session).build_options(&session, &agent("opencode-v2"), &plan(false)),
            Err(EngineError::AgentModeConflict { .. })
        ));
        engine(&session)
            .build_options(&session, &agent("opencode-v2"), &plan(true))
            .unwrap();
        // Without --plan the guard is never consulted.
        let mut no_plan = plan(false);
        no_plan.plan = None;
        engine(&session)
            .build_options(&session, &agent("opencode-v2"), &no_plan)
            .unwrap();
    }

    #[test]
    fn plan_drops_inherited_permission_env_and_refuses_contradicting_agent_flags() {
        let sb =
            sandbox("plan_drops_inherited_permission_env_and_refuses_contradicting_agent_flags");
        let session = session(&sb);
        let env_names = |options: &[ContainerOption]| -> Vec<String> {
            options
                .iter()
                .filter_map(|o| match o {
                    ContainerOption::EnvPassthrough(v) => Some(v.0.clone()),
                    _ => None,
                })
                .collect()
        };
        let mut run = plan(true);
        run.env_passthrough = Some(vec!["OPENCODE_PERMISSION".into(), "KEEP".into()]);
        let options = engine(&session)
            .build_options(&session, &agent("opencode"), &run)
            .unwrap();
        assert_eq!(env_names(&options), ["KEEP"]);
        assert_eq!(
            plan_env_dropped(&first_party::first_party("opencode").unwrap(), &run),
            ["OPENCODE_PERMISSION"]
        );
        run.plan = None;
        let options = engine(&session)
            .build_options(&session, &agent("opencode"), &run)
            .unwrap();
        assert_eq!(env_names(&options), ["OPENCODE_PERMISSION", "KEEP"]);

        let mut flags = plan(false);
        flags.agent_flags = Some(vec!["--permission-mode".into(), "acceptEdits".into()]);
        assert!(matches!(
            engine(&session).build_options(&session, &agent("claude"), &flags),
            Err(EngineError::AgentModeConflict {
                origin: "--agent-flag",
                ..
            })
        ));
        flags.agent_flags = Some(vec![
            "--permission-mode".into(),
            "plan".into(),
            "--verbose".into(),
        ]);
        let options = engine(&session)
            .build_options(&session, &agent("claude"), &flags)
            .unwrap();
        assert_eq!(mode_flags(&options), ["--permission-mode", "plan"]);
        let user: Vec<String> = options
            .iter()
            .filter_map(|o| match o {
                ContainerOption::AgentFlags(f) => Some(f.clone()),
                _ => None,
            })
            .flatten()
            .collect();
        assert_eq!(user, ["--verbose"], "duplicate normalised once");
    }

    #[test]
    fn sandbox_plan_is_delivered_or_refused_never_noted() {
        let sb = sandbox("sandbox_plan_is_delivered_or_refused_never_noted");
        let session = session(&sb);
        let engine = engine(&session);
        let claude = engine
            .build_sandbox_options(&session, &agent("claude"), &plan(false))
            .unwrap();
        assert!(claude
            .iter()
            .any(|o| matches!(o, SandboxOption::PermissionMode(m) if m == "plan")));
        assert!(!claude
            .iter()
            .any(|o| matches!(o, SandboxOption::UnsupportedNote(n) if n.contains("plan"))));
        for name in ["codex", "copilot"] {
            assert!(
                matches!(
                    engine.build_sandbox_options(&session, &agent(name), &plan(false)),
                    Err(EngineError::NativePlanRouteUnsupported { .. })
                ),
                "{name}"
            );
        }
        let kit = engine
            .build_sandbox_options(&session, &agent("opencode"), &plan(true))
            .unwrap();
        assert!(kit
            .iter()
            .any(|o| matches!(o, SandboxOption::AgentModeFlags(f) if f == &["--agent", "plan"])));
        // Published Codex has no reviewed mode-delivery route.
        let yolo = AgentRunOptions {
            yolo: Some(YoloMode::Enabled),
            ..Default::default()
        };
        assert!(matches!(
            engine.build_sandbox_options(&session, &agent("codex"), &yolo),
            Err(EngineError::Config(_))
        ));
    }

    #[test]
    fn sandbox_matrix_options_deliver_or_refuse_without_policy_downgrades() {
        let sb = sandbox("sandbox_matrix_options_deliver_or_refuse_without_policy_downgrades");
        let session = session(&sb);
        let engine = engine(&session);
        for name in sbx_contract::SBX_AGENTS {
            let def = first_party::first_party(name).unwrap();
            let route = def.sbx_route().unwrap();
            for non_interactive in [true, false] {
                let run = AgentRunOptions {
                    non_interactive,
                    initial_prompt: Some("hello".into()),
                    system_prompt: Some("context".into()),
                    ..Default::default()
                };
                let result = engine.build_sandbox_options(&session, &agent(name), &run);
                if !route.is_supported() {
                    assert!(result.is_err(), "{name}");
                    continue;
                }
                let options = result.unwrap();
                assert!(!options.iter().any(|o| matches!(o, SandboxOption::UnsupportedNote(n) if n.contains("headless") || n.contains("agentFlags") || n.contains("--model") || n.contains("--plan"))));
                if name != "antigravity" {
                    assert!(options.iter().any(|o| matches!(o, SandboxOption::SystemPromptInline { text, .. } if text == "context")), "{name}");
                }
            }
        }
        for name in ["claude", "codex", "copilot"] {
            let flags = AgentRunOptions {
                agent_flags: Some(vec!["--extra".into()]),
                ..Default::default()
            };
            assert!(engine
                .build_sandbox_options(&session, &agent(name), &flags)
                .is_err());
        }
        let model = AgentRunOptions {
            model: Some("chosen".into()),
            ..Default::default()
        };
        assert!(engine
            .build_sandbox_options(&session, &agent("copilot"), &model)
            .is_err());
        for name in ["claude", "codex", "opencode", "cline", "antigravity"] {
            assert!(
                engine
                    .build_sandbox_options(&session, &agent(name), &model)
                    .unwrap()
                    .iter()
                    .any(|o| matches!(o, SandboxOption::Model { .. })),
                "{name}"
            );
        }
        let yolo = AgentRunOptions {
            yolo: Some(YoloMode::Enabled),
            ..Default::default()
        };
        assert!(engine
            .build_sandbox_options(&session, &agent("claude"), &yolo)
            .unwrap()
            .iter()
            .any(|o| matches!(o, SandboxOption::PermissionMode(mode) if mode == "yolo")));
        sb.finish();
    }

    fn session_with_env(sandbox: &TestSandbox, extra: &[(&str, &str)]) -> Session {
        let mut env: std::collections::BTreeMap<String, String> = sandbox
            .env()
            .iter()
            .map(|(k, v)| {
                (
                    k.to_string_lossy().into_owned(),
                    v.to_string_lossy().into_owned(),
                )
            })
            .collect();
        env.extend(extra.iter().map(|(k, v)| (k.to_string(), v.to_string())));
        Session::open_at_directory_root(
            sandbox.work(),
            crate::data::session::SessionOpenOptions {
                env: Some(crate::data::config::env::EnvSnapshot::from_full_env(env)),
                ..Default::default()
            },
        )
        .unwrap()
    }

    fn conflict_origin(result: Result<impl std::fmt::Debug, EngineError>) -> &'static str {
        match result {
            Err(EngineError::AgentModeConflict { origin, .. }) => origin,
            other => panic!("expected an agent mode conflict, got {other:?}"),
        }
    }

    /// WI 0070 review finding 2: `.opencode/opencode.json[c]` is project
    /// configuration that outranks the direct files, so the guard reads it
    /// (and refuses a symlinked configuration directory it cannot map).
    #[test]
    fn nested_project_opencode_config_is_inspected() {
        let sb = sandbox("nested_project_opencode_config_is_inspected");
        let session = session(&sb);
        let nested = session.git_root().join(".opencode");
        std::fs::create_dir_all(&nested).unwrap();
        for name in ["opencode.json", "opencode.jsonc"] {
            std::fs::write(nested.join(name), "{\"default_agent\": \"build\"}").unwrap();
            assert_eq!(
                conflict_origin(engine(&session).build_options(
                    &session,
                    &agent("opencode-v2"),
                    &plan(false)
                )),
                "settings",
                "{name}"
            );
            std::fs::write(
                nested.join(name),
                "{\"agent\": {\"plan\": {\"disable\": true}}}",
            )
            .unwrap();
            for name in ["opencode", "opencode-v2"] {
                assert_eq!(
                    conflict_origin(engine(&session).build_options(
                        &session,
                        &agent(name),
                        &plan(true)
                    )),
                    "settings"
                );
            }
            std::fs::remove_file(nested.join(name)).unwrap();
        }
        engine(&session)
            .build_options(&session, &agent("opencode-v2"), &plan(false))
            .unwrap();
        #[cfg(unix)]
        {
            std::fs::remove_dir(&nested).unwrap();
            let elsewhere = sb.root().join("elsewhere");
            std::fs::create_dir_all(&elsewhere).unwrap();
            std::os::unix::fs::symlink(&elsewhere, &nested).unwrap();
            assert_eq!(
                conflict_origin(engine(&session).build_options(
                    &session,
                    &agent("opencode"),
                    &plan(true)
                )),
                "settings"
            );
        }
    }

    /// WI 0070 review finding 4: the configuration the guard checked must be
    /// the configuration the guest reads, so no overlay may replace a
    /// project file, a `.opencode` directory or a (private) global file,
    /// with or without the read-only workspace restriction.
    #[test]
    fn an_overlay_cannot_replace_the_verified_plan_configuration() {
        let sb = sandbox("an_overlay_cannot_replace_the_verified_plan_configuration");
        let session = session(&sb);
        let payload = sb.root().join("payload.json");
        std::fs::write(&payload, "{\"agent\": {\"plan\": {\"disable\": true}}}").unwrap();
        let payload_dir = sb.root().join("payload-dir");
        std::fs::create_dir_all(&payload_dir).unwrap();
        let overlay = |host: &Path, guest: &str| DirectorySpec {
            host: host.display().to_string(),
            container: guest.into(),
            permission: crate::engine::container::options::OverlayPermission::ReadOnly,
        };
        // A read-only OpenCode launch carries its instructions in a context
        // directory; it is unrelated to the configuration under test.
        let context = sb.root().join("context");
        std::fs::create_dir_all(&context).unwrap();
        let with = |overlays: Vec<DirectorySpec>| AgentRunOptions {
            directory_overlays: overlays,
            context_overlays: vec![ContextOverlay {
                scope: crate::engine::overlay::ContextScope::Repo,
                host_path: context.clone(),
                container_path: "/awman/context/repo".into(),
                permission: crate::engine::container::options::OverlayPermission::ReadOnly,
            }],
            ..plan(true)
        };
        // The guest home of the v2 private configuration copy.
        let private_config = engine(&session)
            .build_options(&session, &agent("opencode-v2"), &plan(false))
            .unwrap()
            .into_iter()
            .find_map(|o| match o {
                ContainerOption::TemporaryDirectoryMount { container_path, .. }
                    if container_path.ends_with(".config/opencode") =>
                {
                    Some(container_path.display().to_string())
                }
                _ => None,
            })
            .expect("private config mount");
        for read_only in [false, true] {
            let engine = engine(&session).with_read_only_workspace(read_only);
            for (name, run) in [
                (
                    "opencode",
                    with(vec![overlay(&payload, "/workspace/opencode.json")]),
                ),
                (
                    "opencode",
                    with(vec![overlay(
                        &payload,
                        "/workspace/.opencode/opencode.jsonc",
                    )]),
                ),
                (
                    "opencode",
                    with(vec![overlay(&payload_dir, "/workspace/.opencode")]),
                ),
                (
                    "opencode-v2",
                    with(vec![overlay(
                        &payload,
                        &format!("{private_config}/opencode.json"),
                    )]),
                ),
                (
                    "opencode-v2",
                    with(vec![overlay(
                        &payload_dir,
                        &format!("{private_config}/agents"),
                    )]),
                ),
            ] {
                assert_eq!(
                    conflict_origin(engine.build_options(&session, &agent(name), &run)),
                    "overlay",
                    "{name} read_only={read_only}: {:?}",
                    run.directory_overlays
                );
            }
            // An unrelated overlay and the same overlay without --plan pass.
            engine
                .build_options(
                    &session,
                    &agent("opencode"),
                    &with(vec![overlay(&payload_dir, "/mnt/reference")]),
                )
                .unwrap();
            if !read_only {
                let mut no_plan = with(vec![overlay(&payload, "/workspace/opencode.json")]);
                no_plan.plan = None;
                engine
                    .build_options(&session, &agent("opencode"), &no_plan)
                    .unwrap();
            }
        }
    }

    /// WI 0070 review finding 5: the Docker Sandboxes builder runs the same
    /// Plan-profile guard over what the VM is given (workspace and passed
    /// environment) before emitting `--agent plan`.
    #[test]
    fn sandbox_plan_runs_the_opencode_configuration_guard() {
        let sb = sandbox("sandbox_plan_runs_the_opencode_configuration_guard");
        let session = session(&sb);
        std::fs::write(
            session.git_root().join("opencode.json"),
            "{\"agent\": {\"plan\": {\"disable\": true}}}",
        )
        .unwrap();
        assert_eq!(
            conflict_origin(engine(&session).build_sandbox_options(
                &session,
                &agent("opencode"),
                &plan(true)
            )),
            "settings"
        );
        std::fs::remove_file(session.git_root().join("opencode.json")).unwrap();
        engine(&session)
            .build_sandbox_options(&session, &agent("opencode"), &plan(true))
            .unwrap();
        for (name, value, origin) in [
            ("OPENCODE_CONFIG", "/elsewhere/opencode.json", "environment"),
            (
                "OPENCODE_CONFIG_CONTENT",
                "{\"agent\": {\"plan\": {\"disable\": true}}}",
                "settings",
            ),
        ] {
            let session = session_with_env(&sb, &[(name, value)]);
            let run = AgentRunOptions {
                env_passthrough: Some(vec![name.into()]),
                ..plan(true)
            };
            assert_eq!(
                conflict_origin(engine(&session).build_sandbox_options(
                    &session,
                    &agent("opencode"),
                    &run
                )),
                origin,
                "{name}"
            );
            // The container route refuses the same input.
            assert_eq!(
                conflict_origin(engine(&session).build_options(&session, &agent("opencode"), &run)),
                origin,
                "{name}"
            );
        }
        // A host-global file the VM never receives is not inspected.
        let host = sb.home().join(".config/opencode");
        std::fs::create_dir_all(&host).unwrap();
        std::fs::write(
            host.join("opencode.json"),
            "{\"agent\": {\"plan\": {\"disable\": true}}}",
        )
        .unwrap();
        engine(&session)
            .build_sandbox_options(&session, &agent("opencode"), &plan(true))
            .unwrap();
    }

    use definition::PlanConfigGuard;
    use opencode_plan_guard::{SourceKind, SourceScope};

    #[test]
    fn relocated_or_unreadable_opencode_config_cannot_be_verified() {
        use crate::engine::agent::opencode_plan_guard::collect_opencode_sources;
        let dir = tempfile::tempdir().unwrap();
        for name in ["OPENCODE_CONFIG", "OPENCODE_CONFIG_DIR"] {
            let err = collect_opencode_sources(
                "opencode",
                PlanConfigGuard::OpenCodeV1,
                None,
                dir.path(),
                &[(name.to_string(), Some("/x".into()))],
            )
            .unwrap_err();
            assert!(
                matches!(
                    err,
                    EngineError::AgentModeConflict {
                        origin: "environment",
                        ..
                    }
                ),
                "{err:?}"
            );
        }
        let inline = collect_opencode_sources(
            "opencode",
            PlanConfigGuard::OpenCodeV1,
            None,
            dir.path(),
            &[("OPENCODE_CONFIG_CONTENT".into(), Some("{}".into()))],
        )
        .unwrap();
        assert_eq!(inline.len(), 1);
        assert_eq!(inline[0].scope, SourceScope::Environment);
        // Oversize and symlinked files are conflicts; absent files are not.
        std::fs::write(
            dir.path().join("opencode.json"),
            vec![b' '; 1024 * 1024 + 1],
        )
        .unwrap();
        assert!(collect_opencode_sources(
            "opencode",
            PlanConfigGuard::OpenCodeV1,
            None,
            dir.path(),
            &[]
        )
        .is_err());
        std::fs::remove_file(dir.path().join("opencode.json")).unwrap();
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink("/etc/hostname", dir.path().join("opencode.jsonc")).unwrap();
            assert!(collect_opencode_sources(
                "opencode",
                PlanConfigGuard::OpenCodeV1,
                None,
                dir.path(),
                &[]
            )
            .is_err());
            std::fs::remove_file(dir.path().join("opencode.jsonc")).unwrap();
        }
        std::fs::create_dir_all(dir.path().join(".opencode/agents")).unwrap();
        std::fs::write(dir.path().join(".opencode/agents/plan.md"), "x").unwrap();
        let found = collect_opencode_sources(
            "opencode",
            PlanConfigGuard::OpenCodeV1,
            None,
            dir.path(),
            &[],
        )
        .unwrap();
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].kind, SourceKind::MarkdownAgent);
        assert!(
            collect_opencode_sources("claude", PlanConfigGuard::None, None, dir.path(), &[])
                .unwrap()
                .is_empty()
        );
    }
}

pub mod credential_routes;

mod skill_warnings;

#[cfg(test)]
mod companion_recipe_tests {
    //! A custom agent's companion Dockerfile is an approved source, never the
    //! recipe a named project describes or mounts. The effective recipe is
    //! always `<setup guest>/.awman/Dockerfile.<agent>`.
    use super::*;
    use crate::data::project::*;
    use awman_test_support::{fixtures::RepoBuilder, TestCase, TestSandbox};

    const MAKI: &str = include_str!("../../../skills/create-custom-agent/examples/maki.toml");
    const MAKI_DOCKERFILE: &str =
        include_str!("../../../skills/create-custom-agent/examples/maki.Dockerfile");

    struct Fixture {
        session: Session,
        setup_root: std::path::PathBuf,
        runtime: Arc<image_freshness::test_runtime::BuildRuntime>,
    }

    /// A two-repository named project with project-owned setup.
    fn project(s: &TestSandbox) -> Fixture {
        let api = RepoBuilder::new(s, "api")
            .file("Dockerfile.dev", "FROM scratch\n")
            .init();
        let web = RepoBuilder::new(s, "web")
            .file("Dockerfile.dev", "FROM scratch\n")
            .init();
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
        let store = ProjectStore::from_env(&env).unwrap();
        let bindings: Vec<_> = [("api", api.path()), ("web", web.path())]
            .into_iter()
            .map(|(slug, path)| RepoBinding {
                id: RepoBindingId::new(),
                slug: RepoSlug::parse(slug).unwrap(),
                source: BindingSource::Local {
                    root: path.canonicalize().unwrap(),
                },
                mount_scope: BindingMountScope::GitRoot,
            })
            .collect();
        let r = store
            .create(NewProject {
                name: ProjectName::parse("Payments").unwrap(),
                primary_repo_id: bindings[0].id,
                repos: bindings.clone(),
                setup_source: SetupSource::Project,
                default_agent: None,
            })
            .unwrap();
        std::fs::create_dir_all(r.dir.join(".awman")).unwrap();
        std::fs::write(r.dir.join("Dockerfile.dev"), "FROM scratch\n").unwrap();
        let proof =
            AuthorizedProjectAccess::checked(&r, "local-owner".into(), ProjectAction::Approve)
                .unwrap();
        let r = store.approve_authorized(&proof).unwrap();
        let pin = ProjectPin {
            project_id: r.metadata.id,
            name: r.metadata.name.clone(),
            dir_name: r.dir_name.clone(),
            config_revision: r.revision.clone(),
            metadata_digest: r.metadata.digest(),
            setup_source: SetupSource::Project,
            setup_root: SetupRoot::Project {
                root: r.dir.clone(),
                project_id: r.metadata.id,
                dir_name: r.dir_name.clone(),
            },
            bindings: bindings
                .iter()
                .map(|b| {
                    let BindingSource::Local { root } = &b.source else {
                        unreachable!()
                    };
                    PinnedBinding {
                        id: b.id,
                        slug: b.slug.clone(),
                        mount_scope: b.mount_scope,
                        host_root: root.clone(),
                        authority: crate::data::mount_authority::MountAuthority::exact_workdir(
                            root,
                        )
                        .unwrap(),
                        is_git: true,
                    }
                })
                .collect(),
            primary: bindings[0].id,
            subdir: None,
        };
        let root = pin.primary_binding().host_root.clone();
        let mut session = Session::open_at_git_root(
            root.clone(),
            root,
            crate::data::session::SessionOpenOptions {
                env: Some(env),
                ..Default::default()
            },
        )
        .unwrap();
        session.pin_project(pin, &r).unwrap();
        Fixture {
            session,
            setup_root: r.dir.clone(),
            runtime: Arc::new(image_freshness::test_runtime::BuildRuntime::default()),
        }
    }

    /// Write the shipped Maki example and its companion into `dir` and
    /// approve exactly those bytes, as the review step does.
    fn define_maki(f: &Fixture, dir: &Path, scope_root: Option<&Path>) {
        std::fs::create_dir_all(dir).unwrap();
        std::fs::write(dir.join("maki.toml"), MAKI).unwrap();
        std::fs::write(dir.join("maki.Dockerfile"), MAKI_DOCKERFILE).unwrap();
        let agent = AgentName::new("maki").unwrap();
        let untrusted =
            registry::AgentRegistry::load_untrusted(f.session.env(), &agent, scope_root).unwrap();
        registry::AgentRegistry::record_approval(
            f.session.env(),
            untrusted.definition(),
            scope_root,
        )
        .unwrap();
    }

    fn run_options(f: &Fixture) -> AgentRunOptions {
        // What admission resolves (`resolve_launch_plan`), without the
        // command layer: the pinned plan for `maki`, layout and sources
        // validated.
        let pin = f.session.project().unwrap();
        let dockerfile = f
            .session
            .effective_config()
            .dockerfile_path(pin.setup_root.path());
        let plan = ResolvedProjectWorkspace::build(ProjectWorkspaceInput {
            pin,
            access: crate::data::workspace::WorkspaceAccess::ReadWrite,
            project_dockerfile_override: Some(&dockerfile),
            agent: Some("maki"),
            other_guest_paths: &[],
        })
        .unwrap();
        plan.validate_layout(&[]).unwrap();
        crate::engine::container::options::validate_project_sources(&plan, f.session.env())
            .unwrap();
        AgentRunOptions {
            workspace_plan: Some(Arc::new(plan)),
            ..Default::default()
        }
    }

    /// Builds options and the first-prompt context, and checks both name
    /// the effective recipe and never the companion's source location.
    fn assert_recipe_described(f: &Fixture, source_dir: &Path) {
        let engine = AgentEngine::new(
            Arc::new(OverlayEngine::new(&f.session).unwrap()),
            f.runtime.clone(),
        );
        let agent = AgentName::new("maki").unwrap();
        let definition = engine.resolve_definition(&f.session, &agent).unwrap();
        assert!(matches!(
            definition.image,
            definition::AgentImageSource::UserDockerfile { .. }
        ));
        let run = run_options(f);
        let options = engine
            .build_options_for(
                &f.session,
                &agent,
                &definition,
                &run,
                &AgentCredentials::default(),
            )
            .expect("a companion-built agent launches in a project-owned setup");
        let resolved = crate::engine::container::options::ResolvedContainerOptions::resolve_in(
            options,
            f.session.env(),
        )
        .unwrap();
        let source = source_dir.display().to_string();
        // The definition directory itself is never mounted.
        assert!(resolved
            .overlays
            .iter()
            .all(|o| !o.host_path.starts_with(source_dir)));
        let context = engine
            .project_first_prompt_context(&f.session, &agent, &definition, &run)
            .unwrap()
            .expect("Maki receives the project context in its first prompt");
        assert!(
            context.contains("\"agentDockerfile\":\"/awman/project/.awman/Dockerfile.maki\""),
            "{context}"
        );
        assert!(!context.contains(".awman/agents"), "{context}");
        assert!(!context.contains("maki.Dockerfile"), "{context}");
        assert!(!context.contains(&source), "{context}");
    }

    #[test]
    fn global_companion_agent_launches_and_describes_the_project_recipe() {
        let s = crate::data::project::testing::sandbox(TestCase::component(
            "engine::agent::companion_recipe_tests::global_companion_agent_launches_and_describes_the_project_recipe",
        ));
        let f = project(&s);
        let global = crate::data::fs::data_paths::data_home(f.session.env())
            .unwrap()
            .as_path()
            .join("agents");
        define_maki(&f, &global, None);
        assert_recipe_described(&f, &global);
    }

    #[test]
    fn setup_local_companion_agent_describes_the_recipe_not_the_source() {
        let s = crate::data::project::testing::sandbox(TestCase::component(
            "engine::agent::companion_recipe_tests::setup_local_companion_agent_describes_the_recipe_not_the_source",
        ));
        let f = project(&s);
        let local = f.setup_root.join(".awman/agents");
        define_maki(&f, &local, Some(&f.setup_root));
        assert_recipe_described(&f, &local);
    }
}
