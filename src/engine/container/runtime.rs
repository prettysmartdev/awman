//! `ContainerRuntime` — the container-class `AgentRuntimeEngine` impl.
//!
//! Holds an `Arc<dyn ContainerBackend>` chosen by the `docker()` / `apple()` /
//! `builtin()` constructors (selection between runtimes happens in
//! `agent_runtime::detect`). The concrete backend is invisible outside this
//! module, and every operation below delegates to one explicit backend
//! operation — nothing here shells out itself.
//!
//! Backend-specific operations such as `start_background` are inherent
//! methods; the shared subset is also reachable through `AgentRuntimeEngine`.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;

use crate::data::config::resolved_builtin::BuiltinProcessConfig;
use crate::data::oci_identity::ImageIdentity;
use crate::data::session::{AgentHandle, Session};
use crate::engine::agent_runtime::{
    AgentDetail, AgentInstance, AgentRuntimeEngine, AgentStats, Capabilities, ImageAcquisition,
    ImageImportRequest, ImportedImage, StopOutcome, StopRequest,
};
use crate::engine::container::apple::AppleBackend;
use crate::engine::container::backend::ContainerBackend;
use crate::engine::container::background::{BackgroundContainer, BackgroundLaunchRequest};
use crate::engine::container::docker::DockerBackend;
use crate::engine::container::options::ResolvedContainerOptions;
use crate::engine::container::phase_step::PhaseStepContainerSpec;
use crate::engine::error::EngineError;

/// A container image row returned by image-listing queries. Used by
/// `awman clean` to enumerate dangling awman images eligible for removal.
#[derive(Debug, Clone)]
pub struct ContainerImageInfo {
    /// Image ID (short or full).
    pub id: String,
    /// `repository:tag` label, or `<none>:<none>` for untagged images.
    pub repo_tag: String,
    /// Human-readable size string reported by the runtime (e.g. "1.2GB").
    pub size: String,
}

/// Installed image metadata. Sizes are bytes (zero when the store cannot
/// report a size); labels come from the image config or the import catalog.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImageMetadata {
    pub id: String,
    /// Selected platform manifest, when reported. `id` can instead identify
    /// a config or an image index and must not be used as an import receipt.
    pub manifest_digest: Option<crate::data::oci_identity::Digest>,
    pub tags: Vec<String>,
    pub labels: BTreeMap<String, String>,
    pub size_bytes: u64,
}

/// Capabilities shared by the CLI-driven container backends (Docker, Apple
/// Containers): image-based, built locally, ephemeral, arbitrary mounts/env,
/// label-based session attribution, fractional CPU limits.
pub(super) static CONTAINER_CAPABILITIES: Capabilities = Capabilities {
    image_acquisition: ImageAcquisition::Build,
    per_launch_vm_settings: false,
};

/// The process-wide part of the builtin microVM backend's settings: one
/// builtin runtime per process owns these. Resolved from the effective config
/// the process starts with (`agent_runtime::detect_effective`) before
/// `ContainerRuntime::builtin` is called.
///
/// Everything a launch is sized and confined by (default vCPUs and memory,
/// network policy) is per session instead: it arrives with each launch as
/// [`BuiltinLaunchSettings`](crate::data::config::builtin_launch::BuiltinLaunchSettings),
/// resolved from that session's own config.
/// Image sources, registries and the builder flag are per-session image
/// acquisition inputs and never live here either.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BuiltinRuntimeSettings {
    /// Private state root (catalog, caches, control sockets).
    pub state_dir: PathBuf,
    /// The ambient `MSB_*` overrides present in the environment. Any entry
    /// makes the backend refuse to start (`AmbientRuntimeOverride`).
    pub ambient_overrides: Vec<&'static str>,
    /// Running under test isolation without `AWMAN_TEST_BUILTIN`: the real
    /// runtime must not be touched.
    pub test_isolation: bool,
}

impl BuiltinRuntimeSettings {
    /// Select the process-owned fields Layer 0 resolved. All merging and
    /// defaults have already happened there.
    pub fn resolve(resolved: &BuiltinProcessConfig) -> Self {
        Self {
            state_dir: resolved.state_dir.clone(),
            ambient_overrides: resolved.ambient_overrides.clone(),
            test_isolation: resolved.test_isolation,
        }
    }
}

/// [`ContainerRuntime::runtime_name`] of the builtin microVM backend.
pub const BUILTIN_RUNTIME_NAME: &str = "builtin";

/// Image probes must honor the selected runtime's grant. A Docker grant cannot
/// authorize builtin or Apple execution, and vice versa.
pub(crate) fn probe_isolation_permits(
    runtime: &str,
    env: &crate::data::config::env::EnvSnapshot,
) -> bool {
    !env.test_isolation()
        || match runtime {
            "docker" => env.test_docker(),
            "apple-containers" => env.test_apple_container(),
            BUILTIN_RUNTIME_NAME => env.test_builtin(),
            _ => false,
        }
}

pub struct ContainerRuntime {
    env: crate::data::config::env::EnvSnapshot,
    backend: Arc<dyn ContainerBackend>,
    phase_tools_cache: std::sync::Mutex<crate::data::fs::phase_tools_cache::PhaseToolsCache>,
    /// In-image agent CLI version results by (image id, requirement), so a launch
    /// probes each image identity once (WI 0157).
    agent_version_cache: super::agent_version::AgentVersionCache,
}

// Endpoint buckets prevent a daemon's first Docker from becoming every
// instance's Docker. Weak entries retain no instance environment after its
// last handle is dropped. Even within one endpoint, different PATH, cwd or
// credentials require distinct handles.
type CliEndpointKey = (&'static str, Option<String>, Option<String>);
type CliRuntimeHandles =
    std::collections::BTreeMap<CliEndpointKey, Vec<std::sync::Weak<ContainerRuntime>>>;
static CLI_HANDLES: std::sync::OnceLock<std::sync::Mutex<CliRuntimeHandles>> =
    std::sync::OnceLock::new();

fn new_phase_tools_cache(
    env: &crate::data::config::env::EnvSnapshot,
) -> std::sync::Mutex<crate::data::fs::phase_tools_cache::PhaseToolsCache> {
    let cache = crate::data::fs::data_paths::data_home(env)
        .map(|root| crate::data::fs::phase_tools_cache::PhaseToolsCache::load(&root))
        .unwrap_or_else(|_| crate::data::fs::phase_tools_cache::PhaseToolsCache::in_memory());
    std::sync::Mutex::new(cache)
}

impl ContainerRuntime {
    fn cli_handle(kind: &'static str, env: crate::data::config::env::EnvSnapshot) -> Arc<Self> {
        let (context, host) = env.runtime_endpoint();
        let registry = CLI_HANDLES.get_or_init(Default::default);
        let mut handles = registry.lock().unwrap_or_else(|p| p.into_inner());
        handles.retain(|_, entries| {
            entries.retain(|entry| entry.strong_count() != 0);
            !entries.is_empty()
        });
        let entries = handles.entry((kind, context, host)).or_default();
        if let Some(runtime) = entries
            .iter()
            .filter_map(std::sync::Weak::upgrade)
            .find(|rt| rt.env == env)
        {
            return runtime;
        }
        let runtime = Arc::new(match kind {
            "docker" => Self::docker_in(env),
            _ => Self::apple_in(env),
        });
        entries.push(Arc::downgrade(&runtime));
        runtime
    }

    pub fn docker_handle(env: crate::data::config::env::EnvSnapshot) -> Arc<Self> {
        Self::cli_handle("docker", env)
    }
    pub fn apple_handle(env: crate::data::config::env::EnvSnapshot) -> Arc<Self> {
        Self::cli_handle("container", env)
    }

    /// Construct with the Docker backend.
    pub fn docker() -> Self {
        Self::docker_in(crate::engine::host_cli::process_env())
    }

    pub fn docker_in(env: crate::data::config::env::EnvSnapshot) -> Self {
        Self {
            backend: Arc::new(DockerBackend::new(env.clone())),
            phase_tools_cache: new_phase_tools_cache(&env),
            agent_version_cache: Default::default(),
            env,
        }
    }

    /// Construct with the Apple Containers backend. The macOS platform guard
    /// lives in `agent_runtime::detect`; constructing this directly on a
    /// non-mac host yields a runtime whose probes simply fail.
    pub fn apple() -> Self {
        Self::apple_in(crate::engine::host_cli::process_env())
    }

    pub fn apple_in(env: crate::data::config::env::EnvSnapshot) -> Self {
        Self {
            backend: Arc::new(AppleBackend::new(env.clone())),
            phase_tools_cache: new_phase_tools_cache(&env),
            agent_version_cache: Default::default(),
            env,
        }
    }

    /// Construct with the builtin microVM backend. Transient startup
    /// unavailability retains the selected runtime and retries on observation.
    /// Unsupported targets, ambient overrides and invalid configuration fail.
    pub fn builtin(settings: BuiltinRuntimeSettings) -> Result<Self, EngineError> {
        Self::open_builtin(Box::new(move || {
            crate::engine::container::builtin::open(settings.clone())
        }))
    }

    /// Preserve the process binding for one-shot cleanup. Opening the
    /// normal backend here could create or upgrade the store before preview.
    pub(crate) fn builtin_inventory(env: crate::data::config::env::EnvSnapshot) -> Arc<Self> {
        let backend = super::deferred::DeferredBackend::new(Box::new(|| {
            Err(EngineError::BuiltinRuntimeUnavailable {
                reason: "cleanup uses read-only builtin discovery".into(),
            })
        }));
        Arc::new(Self {
            backend: Arc::new(backend),
            phase_tools_cache: new_phase_tools_cache(&env),
            agent_version_cache: Default::default(),
            env,
        })
    }

    pub(super) fn open_builtin(
        open: Box<super::deferred::OpenBackend>,
    ) -> Result<Self, EngineError> {
        let backend = match open() {
            Ok(backend) => backend,
            Err(EngineError::BuiltinRuntimeUnavailable { .. }) => {
                Arc::new(super::deferred::DeferredBackend::new(open))
            }
            Err(e) => return Err(e),
        };
        let env = crate::engine::host_cli::process_env();
        Ok(Self {
            backend,
            phase_tools_cache: new_phase_tools_cache(&env),
            agent_version_cache: Default::default(),
            env,
        })
    }

    pub fn env(&self) -> &crate::data::config::env::EnvSnapshot {
        &self.env
    }

    /// Runtime observations and handles may only be reused for this endpoint.
    pub fn endpoint_key(&self) -> (Option<String>, Option<String>) {
        self.env.runtime_endpoint()
    }

    /// Static name of the chosen backend (e.g. `"docker"`).
    pub fn runtime_name(&self) -> &'static str {
        self.backend.name()
    }

    /// User-facing display name for the chosen backend
    /// (e.g. `"Docker"`, `"Apple Containers"`).
    pub fn display_name(&self) -> &'static str {
        self.backend.display_name()
    }

    /// Static description of what the chosen backend can do.
    pub fn capabilities(&self) -> &Capabilities {
        self.backend.capabilities()
    }

    /// One-line notices from opening the backend (an in-place builtin
    /// catalog upgrade), each returned once.
    pub fn take_notices(&self) -> Vec<String> {
        self.backend.take_notices()
    }

    /// Build a fully-configured `AgentInstance` from pre-resolved options.
    pub fn build(
        &self,
        mut options: ResolvedContainerOptions,
    ) -> Result<Box<dyn AgentInstance>, EngineError> {
        if options.host_env.is_none() {
            options.host_env = Some(self.env.clone());
        }
        options.validate_read_only_workspace()?;
        options.validate_caller_env()?;
        options.register_output_secrets();
        let redaction = options.output_redaction.clone();
        let instance = self.backend.build(options)?;
        Ok(crate::engine::agent_runtime::execution::with_output_redaction(instance, redaction))
    }

    pub fn list_running(&self, session: &Session) -> Result<Vec<AgentHandle>, EngineError> {
        self.backend.list_running(session)
    }

    /// Build a container image, streaming output line-by-line through
    /// `on_line`. Returns an error when the build fails or the backend
    /// cannot build images. The request carries its own labels: image prep
    /// hashes the staged recipe it builds and sets them
    /// ([`BuildRequest::with_inputs`]); nothing is re-read here.
    ///
    /// [`BuildRequest::with_inputs`]: crate::engine::container::BuildRequest::with_inputs
    pub fn build_image(
        &self,
        request: &crate::engine::container::BuildRequest,
        on_line: &mut dyn FnMut(&str),
    ) -> Result<(), EngineError> {
        self.backend.build_image(request, on_line)
    }

    pub fn inspect_image(&self, tag: &str) -> Result<Option<ImageMetadata>, EngineError> {
        self.backend.inspect_image(tag)
    }

    /// A missing image or a mismatched inputs label returns `None`.
    pub fn image_with_inputs(
        &self,
        tag: &str,
        expected: &crate::data::image_inputs::InputsHash,
    ) -> Result<Option<ImageMetadata>, EngineError> {
        Ok(self.inspect_image(tag)?.filter(|image| {
            expected.matches_label(
                image
                    .labels
                    .get(crate::data::image_inputs::INPUTS_LABEL)
                    .map(String::as_str),
            )
        }))
    }

    pub fn list_images_by_repo(
        &self,
        repo: &crate::data::image_inputs::RepoKey,
    ) -> Result<Vec<ImageMetadata>, EngineError> {
        self.backend.list_images_by_repo(repo)
    }

    /// The image's effective `$HOME` (see `ContainerBackend::image_home_dir`).
    /// Used by `AgentEngine::build_options` to mount agent settings overlays
    /// at the path the running container's user actually reads — when the
    /// `Dockerfile.<agent>` has been changed but the image hasn't been
    /// rebuilt, the image is the authority, not the Dockerfile. The one
    /// place lookup failures are filtered: `None` when the image is missing
    /// or the runtime is unreachable (the agent then runs at `/root`), and
    /// [`EngineError::ImageHomeUnknown`] passed through.
    pub fn image_home_dir(&self, tag: &str) -> Result<Option<String>, EngineError> {
        match self.backend.image_home_dir(tag) {
            Err(e @ EngineError::ImageHomeUnknown { .. }) => Err(e),
            Err(_) => Ok(None),
            Ok(home) => Ok(home),
        }
    }

    /// Best-effort check whether an image tag exists locally on the runtime.
    /// Probes time out after 10 seconds to avoid hanging when the daemon is
    /// unresponsive.
    pub fn image_exists(&self, tag: &str) -> bool {
        self.backend.image_exists(tag).unwrap_or(false)
    }

    /// Stable image content identity for metadata caches; falls back to the tag.
    pub fn image_id(&self, tag: &str) -> Option<String> {
        self.backend.image_id(tag).ok().flatten()
    }

    /// Run a bounded, mount-free tool probe in an existing container image.
    /// This path never builds or imports an image.
    pub fn probe_phase_tools(
        &self,
        image: &str,
        tools: &[&str],
    ) -> crate::engine::container::phase_tools::PhaseToolsStatus {
        let Ok(mut cache) = self.phase_tools_cache.lock() else {
            return crate::engine::container::phase_tools::PhaseToolsStatus::Unknown {
                reason: "phase tools cache unavailable".into(),
            };
        };
        crate::engine::container::phase_tools::probe(self, image, tools, &mut cache)
    }

    pub(super) fn run_probe(
        &self,
        request: &crate::engine::container::backend::ProbeRequest<'_>,
    ) -> Result<String, EngineError> {
        self.backend.run_probe(request)
    }

    /// List all running awman containers without requiring a session.
    /// Used by the TUI event loop for stats polling.
    pub fn list_running_all(&self) -> Result<Vec<AgentHandle>, EngineError> {
        self.backend.list_running_all()
    }

    pub fn stats(&self, handle: &AgentHandle) -> Result<AgentStats, EngineError> {
        self.backend.stats(handle)
    }

    pub fn stop(
        &self,
        handle: &AgentHandle,
        request: &StopRequest,
    ) -> Result<StopOutcome, EngineError> {
        self.backend.stop(handle, request)
    }

    /// List stopped (exited/dead) awman containers eligible for cleanup.
    /// Running and paused containers are never returned. Used by `awman clean`.
    pub fn list_stopped(&self) -> Result<Vec<AgentHandle>, EngineError> {
        self.backend.list_stopped()
    }

    /// List dangling awman images (superseded by a newer build of the same
    /// tag). Used by `awman clean`.
    pub fn list_dangling_images(&self) -> Result<Vec<ContainerImageInfo>, EngineError> {
        self.backend.list_dangling_images()
    }

    /// Remove a container by id/name. Returns an error when the runtime refuses
    /// (e.g. the container transitioned back to running between discovery and
    /// deletion). Used by `awman clean` for per-item failure handling.
    pub fn remove_container(&self, id: &str) -> Result<(), EngineError> {
        self.backend.remove_agent(id)
    }

    /// Remove an image by id or tag. Returns an error when the runtime refuses (e.g.
    /// the image is still referenced by a container). Used by `awman clean`.
    pub fn remove_image(&self, id: &str) -> Result<(), EngineError> {
        self.backend.remove_image(id)
    }

    /// Attach to an already-running container this process did not start.
    /// Delegates to the backend; the returned instance runs through the
    /// existing `run_with_frontend` path.
    pub fn attach(&self, handle: &AgentHandle) -> Result<Box<dyn AgentInstance>, EngineError> {
        self.backend.attach(handle)
    }

    /// List running awman containers whose name starts with `prefix`.
    pub fn list_running_with_name_prefix(
        &self,
        prefix: &str,
    ) -> Result<Vec<AgentHandle>, EngineError> {
        self.backend.list_running_with_name_prefix(prefix)
    }

    /// Build a foreground container for one setup/teardown step: the step's
    /// command is its only process and a frontend's PTY attaches through
    /// `run_with_frontend`, exactly as for an agent. The interactive
    /// counterpart of [`ContainerRuntime::start_background`]; see
    /// [`PhaseStepContainerSpec`] for the container's shape.
    pub fn build_phase_step(
        &self,
        spec: &PhaseStepContainerSpec<'_>,
    ) -> Result<Box<dyn AgentInstance>, EngineError> {
        self.build(ResolvedContainerOptions::resolve_in(
            spec.protected_options(&self.env)?,
            &self.env,
        )?)
    }

    /// Build a phase with its session environment (including private spool home).
    pub fn build_phase_step_in(
        &self,
        spec: &PhaseStepContainerSpec<'_>,
        env: &crate::data::config::env::EnvSnapshot,
    ) -> Result<Box<dyn AgentInstance>, EngineError> {
        self.build(ResolvedContainerOptions::resolve_in(
            spec.protected_options(env)?,
            env,
        )?)
    }

    /// A project phase container runs the image revision the invocation's
    /// first container used (F02).
    fn pin_project_image(
        &self,
        project: &super::phase_step::ProjectPhaseSpec<'_>,
    ) -> Result<(), EngineError> {
        if let Ok(Some(meta)) = self.inspect_image(project.image) {
            project
                .view
                .plan()
                .pin_image(project.image, &meta.id)
                .map_err(|e| EngineError::Config(e.to_string()))?;
        }
        Ok(())
    }

    pub fn build_project_phase_step_in(
        &self,
        spec: &PhaseStepContainerSpec<'_>,
        project: &super::phase_step::ProjectPhaseSpec<'_>,
        env: &crate::data::config::env::EnvSnapshot,
    ) -> Result<Box<dyn AgentInstance>, EngineError> {
        let mut options = spec.project_options(project)?;
        options.host_env = Some(env.clone());
        options.validate_project_workspace(project.view)?;
        self.pin_project_image(project)?;
        self.build(options)
    }

    pub fn start_project_background(
        &self,
        request: &BackgroundLaunchRequest<'_>,
        project: &super::phase_step::ProjectPhaseSpec<'_>,
    ) -> Result<BackgroundContainer, EngineError> {
        if request.workdir != project.view.cwd()
            || request.image != project.image
            || request.overlays != project.overlays
            || request.env != project.env
            || request.builtin_launch != project.builtin_launch
        {
            return Err(EngineError::Config(
                "background image/cwd/settings differ from project view".into(),
            ));
        }
        let spec = PhaseStepContainerSpec {
            private_git: request.private_git,
            image: project.image,
            workdir: project.view.cwd(),
            overlays: project.overlays,
            env: project.env,
            literal_env: request.literal_env,
            host_access: request.host_access,
            builtin_launch: project.builtin_launch,
            command: "sleep infinity",
            step_env: None,
        };
        self.pin_project_image(project)?;
        let mut options = spec.project_options(project)?;
        options.host_env = Some(self.env.clone());
        options.interactive = false;
        options.remove_on_exit = false;
        options.name = request.name.map(super::options::ContainerName::new);
        for (key, value) in request.labels {
            if key == "awman"
                || key.starts_with("awman.project")
                || key.starts_with("awman.git-protection")
            {
                return Err(EngineError::Config(
                    "reserved project background label".into(),
                ));
            }
            options.labels.push((key.clone(), value.clone()));
        }
        options
            .env_overrides
            .extend(request.secret_env.iter().cloned());
        options.validate_caller_env()?;
        options.register_output_secrets();
        options.validate_project_workspace(project.view)?;
        options
            .require_protected_git_view(self.backend.protected_git_view(), self.backend.name())?;
        let private_git = options.private_git.clone();
        let redaction = options.output_redaction.clone();
        let id = self.backend.start_project_background(options, request)?;
        Ok(BackgroundContainer::new(
            id,
            Arc::clone(&self.backend),
            project.view.cwd().display().to_string(),
            private_git,
            redaction,
        ))
    }

    /// Start a background container for setup/teardown execution.
    ///
    /// Delegates to the backend's `start_background`. The returned
    /// `BackgroundContainer` retains a shared reference to the backend so
    /// later `exec` and `kill` calls flow through the same trait. The builtin
    /// backend sizes and confines the container with the request's
    /// `builtin_launch`, exactly as it does a foreground launch.
    pub fn launch_background(
        &self,
        request: &BackgroundLaunchRequest<'_>,
    ) -> Result<BackgroundContainer, EngineError> {
        self.launch_background_with_exclusions(request, &[])
    }

    /// [`Self::launch_background`] with the Default workspace's exclusion
    /// plans (WI 0177). An empty slice behaves exactly as before; otherwise
    /// the plans are checked against this runtime's capability and joined
    /// to the protected options before they are resolved.
    pub fn launch_background_with_exclusions(
        &self,
        request: &BackgroundLaunchRequest<'_>,
        plans: &[crate::data::workspace::WorkspaceExclusionPlan],
    ) -> Result<BackgroundContainer, EngineError> {
        self.capabilities()
            .require_workspace_exclusions(plans, self.backend.name())?;
        // All background phases use the resolved option pipeline, including
        // Default workspaces. The legacy raw argv path cannot express a plan.
        let spec = PhaseStepContainerSpec {
            private_git: request.private_git,
            image: request.image,
            workdir: request.workdir,
            overlays: request.overlays,
            env: request.env,
            literal_env: request.literal_env,
            host_access: request.host_access,
            builtin_launch: request.builtin_launch,
            command: "sleep infinity",
            step_env: None,
        };
        let mut protected = spec.protected_options(&self.env)?;
        if !plans.is_empty() {
            protected.push(super::options::ContainerOption::WorkspaceExclusions(
                plans.to_vec(),
            ));
        }
        let mut options = ResolvedContainerOptions::resolve_in(protected, &self.env)?;
        options.interactive = false;
        options.remove_on_exit = false;
        options.name = request.name.map(super::options::ContainerName::new);
        for (key, value) in request.labels {
            if key == "awman"
                || key.starts_with(crate::data::git_layout::GIT_PROTECTION_LABEL)
                || key.starts_with("awman.project")
            {
                return Err(EngineError::Config("reserved background label".into()));
            }
            options.labels.push((key.clone(), value.clone()));
        }
        options.env_overrides.extend(
            request
                .secret_env
                .iter()
                .filter(|(key, _)| !request.literal_env.contains_key(key))
                .cloned(),
        );
        options.validate_caller_env()?;
        options.register_output_secrets();
        options.validate_read_only_workspace()?;
        options
            .require_protected_git_view(self.backend.protected_git_view(), self.backend.name())?;
        let private_git = options.private_git.clone();
        let redaction = options.output_redaction.clone();
        let container_id = self.backend.start_project_background(options, request)?;

        let workdir_str = spec.guest_workdir().display().to_string();
        Ok(BackgroundContainer::new(
            container_id,
            Arc::clone(&self.backend),
            workdir_str,
            private_git,
            redaction,
        ))
    }

    /// Start an idle container with the launching session's resolved settings.
    pub fn start_background(
        &self,
        request: &BackgroundLaunchRequest<'_>,
    ) -> Result<BackgroundContainer, EngineError> {
        self.launch_background(request)
    }

    /// Best-effort check whether the container runtime is reachable.
    /// Returns `false` when `docker info` (or equivalent) fails or times out.
    pub fn is_available(&self) -> bool {
        self.backend.is_available().is_ok()
    }

    /// Why the runtime is unreachable, or `Ok` when it is reachable. The
    /// detailed form of [`Self::is_available`].
    pub fn availability(&self) -> Result<(), EngineError> {
        self.backend.is_available()
    }
}

impl AgentRuntimeEngine for ContainerRuntime {
    fn project_resources_present(
        &self,
        project_id: crate::data::project::ProjectId,
    ) -> Result<bool, EngineError> {
        self.backend.project_resources_present(project_id)
    }
    fn host_access_address(&self) -> Result<Option<std::net::IpAddr>, EngineError> {
        self.backend.host_access_address()
    }
    fn launch_cli(&self) -> Option<std::path::PathBuf> {
        self.backend.launch_cli()
    }
    fn project_runtime_endpoint(&self) -> Result<String, EngineError> {
        self.backend.project_runtime_endpoint()
    }
    fn inspect_image(&self, tag: &str) -> Result<Option<ImageMetadata>, EngineError> {
        self.inspect_image(tag)
    }

    fn list_images_by_repo(
        &self,
        repo: &crate::data::image_inputs::RepoKey,
    ) -> Result<Vec<ImageMetadata>, EngineError> {
        self.list_images_by_repo(repo)
    }

    fn remove_image(&self, reference: &str) -> Result<(), EngineError> {
        self.remove_image(reference)
    }
    fn runtime_name(&self) -> &'static str {
        ContainerRuntime::runtime_name(self)
    }

    fn runtime_kind(&self) -> Option<crate::data::config::runtime::RuntimeKind> {
        Some(self.backend.kind())
    }

    fn display_name(&self) -> &'static str {
        ContainerRuntime::display_name(self)
    }

    fn capabilities(&self) -> &Capabilities {
        ContainerRuntime::capabilities(self)
    }

    fn protected_git_view(&self) -> bool {
        self.backend.protected_git_view()
    }

    fn is_available(&self) -> bool {
        ContainerRuntime::is_available(self)
    }

    fn availability(&self) -> Result<(), EngineError> {
        ContainerRuntime::availability(self)
    }

    fn build(
        &self,
        options: ResolvedContainerOptions,
    ) -> Result<Box<dyn AgentInstance>, EngineError> {
        ContainerRuntime::build(self, options)
    }

    fn list_running(&self, session: &Session) -> Result<Vec<AgentHandle>, EngineError> {
        ContainerRuntime::list_running(self, session)
    }

    fn list_running_all(&self) -> Result<Vec<AgentHandle>, EngineError> {
        ContainerRuntime::list_running_all(self)
    }

    fn stats(&self, handle: &AgentHandle) -> Result<AgentStats, EngineError> {
        ContainerRuntime::stats(self, handle)
    }

    fn list_stopped(&self) -> Result<Vec<AgentHandle>, EngineError> {
        ContainerRuntime::list_stopped(self)
    }

    fn resource_label(
        &self,
        handle: &AgentHandle,
        key: &str,
    ) -> Result<Option<String>, EngineError> {
        self.backend.resource_label(handle, key)
    }
    fn inspect(&self, handle: &AgentHandle) -> Result<AgentDetail, EngineError> {
        self.backend.inspect(handle)
    }

    fn stop(
        &self,
        handle: &AgentHandle,
        request: &StopRequest,
    ) -> Result<StopOutcome, EngineError> {
        ContainerRuntime::stop(self, handle, request)
    }

    fn attach(&self, handle: &AgentHandle) -> Result<Box<dyn AgentInstance>, EngineError> {
        ContainerRuntime::attach(self, handle)
    }

    fn list_running_with_name_prefix(&self, prefix: &str) -> Result<Vec<AgentHandle>, EngineError> {
        ContainerRuntime::list_running_with_name_prefix(self, prefix)
    }

    fn list_all_with_name_prefix(&self, prefix: &str) -> Result<Vec<AgentHandle>, EngineError> {
        self.backend.list_all_with_name_prefix(prefix)
    }

    fn list_all_with_label(&self, key: &str, value: &str) -> Result<Vec<AgentHandle>, EngineError> {
        self.backend.list_all_with_label(key, value)
    }

    fn reattach_after_owner_exit(&self) -> bool {
        self.backend.reattach_after_owner_exit()
    }

    fn remove_agent_checked(
        &self,
        handle: &AgentHandle,
        execution: &str,
    ) -> Result<(), EngineError> {
        self.backend.remove_agent_checked(handle, execution)
    }

    fn remove_agent(&self, id: &str) -> Result<(), EngineError> {
        self.backend.remove_agent(id)
    }

    fn image_exists(&self, tag: &str) -> Result<bool, EngineError> {
        Ok(ContainerRuntime::image_exists(self, tag))
    }

    fn image_home_dir(&self, tag: &str) -> Result<Option<String>, EngineError> {
        ContainerRuntime::image_home_dir(self, tag)
    }

    fn probe_agent_cli_version(
        &self,
        tag: &str,
        requirement: &crate::engine::agent::definition::CliMajorRequirement,
    ) -> crate::engine::container::agent_version::CliVersionStatus {
        crate::engine::container::agent_version::probe_cli_version_cached(
            self,
            &self.agent_version_cache,
            tag,
            requirement,
        )
    }

    fn build_image(
        &self,
        request: &crate::engine::container::BuildRequest,
        on_line: &mut dyn FnMut(&str),
    ) -> Result<(), EngineError> {
        ContainerRuntime::build_image(self, request, on_line)
    }

    fn import_image(
        &self,
        request: &ImageImportRequest,
        sink: &mut dyn crate::data::message::UserMessageSink,
    ) -> Result<ImportedImage, EngineError> {
        self.backend.import_image(request, sink)
    }

    fn import_image_cancellable(
        &self,
        request: &ImageImportRequest,
        sink: &mut dyn crate::data::message::UserMessageSink,
        cancel: &crate::engine::oci::CancelToken,
    ) -> Result<ImportedImage, EngineError> {
        self.backend.import_image_cancellable(request, sink, cancel)
    }

    fn import_image_in(
        &self,
        request: &ImageImportRequest,
        env: &crate::data::config::env::EnvSnapshot,
        sink: &mut dyn crate::data::message::UserMessageSink,
        cancel: &crate::engine::oci::CancelToken,
    ) -> Result<ImportedImage, EngineError> {
        self.backend
            .import_image_cancellable_in(request, env, sink, cancel)
    }

    fn image_identity(&self, tag: &str) -> Result<Option<ImageIdentity>, EngineError> {
        self.backend.image_identity(tag)
    }

    fn image_matches_source(&self, request: &ImageImportRequest) -> Result<bool, EngineError> {
        self.backend.image_matches_source(request)
    }
}

/// Wait for a child process with a timeout. Kills the process and returns
/// `None` if the deadline elapses. Prevents unit tests and readiness checks
/// from hanging indefinitely when the Docker daemon is unresponsive.
pub(crate) fn wait_with_timeout(
    mut child: std::process::Child,
    timeout: std::time::Duration,
) -> Option<std::process::ExitStatus> {
    let start = std::time::Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return Some(status),
            Ok(None) => {
                if start.elapsed() >= timeout {
                    let _ = child.kill();
                    let _ = child.wait();
                    return None;
                }
                std::thread::sleep(std::time::Duration::from_millis(50));
            }
            Err(_) => return None,
        }
    }
}

#[cfg(test)]
mod capability_tests {
    //! Every remaining backend states how it obtains images and whether it
    //! takes per-launch VM settings; nothing else distinguishes them.
    use super::*;
    use crate::engine::agent_runtime::{AgentRuntimeEngine, ImageAcquisition};

    #[test]
    fn docker_and_apple_build_while_builtin_imports_and_takes_per_launch_vm_settings() {
        let env = crate::engine::host_cli::process_env();
        for runtime in [
            ContainerRuntime::docker_in(env.clone()),
            ContainerRuntime::apple_in(env),
        ] {
            let caps = AgentRuntimeEngine::capabilities(&runtime);
            assert_eq!(caps.image_acquisition, ImageAcquisition::Build);
            assert!(!caps.per_launch_vm_settings);
        }
        // A builtin runtime that is not reachable yet is still the builtin
        // runtime: deferred, with the builtin backend's capabilities.
        let builtin = ContainerRuntime::open_builtin(Box::new(|| {
            Err(EngineError::BuiltinRuntimeUnavailable {
                reason: "not started".into(),
            })
        }))
        .unwrap();
        let caps = AgentRuntimeEngine::capabilities(&builtin);
        assert_eq!(caps.image_acquisition, ImageAcquisition::Import);
        assert!(caps.per_launch_vm_settings);
    }
}
