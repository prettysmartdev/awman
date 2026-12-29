//! `engine::agent_runtime` — the Layer 1 `AgentRuntimeEngine` trait family.
//!
//! Abstracts over awman's agent-isolation backends. Every backend is a
//! `ContainerRuntime` (Docker, Apple Containers, the builtin microVM
//! runtime); Layer 2 sees only `Arc<dyn AgentRuntimeEngine>` and this
//! module's types. Backend-specific operations (image builds, background
//! containers) stay as inherent methods on `ContainerRuntime`, reached
//! through the typed handle `agent_runtime::detect()` hands back.

use std::collections::BTreeMap;
use std::sync::Arc;

use crate::data::config::effective::EffectiveConfig;
use crate::data::config::env::Env;
use crate::data::config::file::ConfigFile;
use crate::data::config::flags::FlagConfig;
use crate::data::config::image_source::{ImageSourceSpec, RegistryHostConfig};
use crate::data::config::runtime::RuntimeSelection;
use crate::data::oci_identity::{ImageIdentity, OciPlatform};
use crate::data::session::Session;
use crate::engine::container::options::ResolvedContainerOptions;
use crate::engine::container::runtime::BuiltinRuntimeSettings;
use crate::engine::container::ContainerRuntime;
use crate::engine::error::EngineError;

pub mod background;
pub mod capabilities;

pub mod execution;
pub mod frontend;
pub(crate) mod launch_client;
pub mod output_tail;
pub mod program_status;
pub mod session;
pub mod stop;

pub use background::{AgentExec, ExecOutput};
pub use capabilities::{Capabilities, ImageAcquisition};
pub use execution::{
    AgentDetail, AgentExecution, AgentExitInfo, AgentHandle, AgentHandlePreview, AgentInstance,
    AgentOwner, AgentStats, CancelHandle, StuckEvent,
};
pub use frontend::{AgentFrontend, AgentIo, AgentProgress, AgentStatus};
pub use output_tail::{OutputTail, DEFAULT_OUTPUT_TAIL_LINES};
pub use stop::{StopOutcome, StopRequest};

/// What every agent runtime must support. The trait surface Layer 2
/// programs against; backend-specific decisions branch on
/// `capabilities()` or `runtime_name()`, never on concrete types.
pub trait AgentRuntimeEngine: Send + Sync {
    /// Whether any runtime resource labeled for this project still exists, for
    /// any invocation (crash-lease reconciliation). Implementations must
    /// include stopped-but-not-removed containers; `Err` means absence was not
    /// proven, which is also the answer of a runtime that cannot inspect.
    fn project_resources_present(
        &self,
        _project_id: crate::data::project::ProjectId,
    ) -> Result<bool, EngineError> {
        Err(EngineError::NotImplemented("project resource inspection"))
    }
    /// A stable identity of the endpoint `project_resources_present` asks
    /// (for Docker, the daemon ID). A project-use marker records it when a
    /// launch acquires its lease; reconciliation trusts an absence proof only
    /// from the same endpoint. `Err` means no identity, so no proof.
    fn project_runtime_endpoint(&self) -> Result<String, EngineError> {
        Err(EngineError::NotImplemented(
            "project runtime endpoint identity",
        ))
    }
    /// The program whose process creates a container and can outlive awman
    /// ([`launch_client::LaunchClient`]). `None` when this runtime has none.
    fn launch_cli(&self) -> Option<std::path::PathBuf> {
        None
    }
    /// The one address of this machine on which a process can listen so that
    /// this runtime's agents reach it as `host.awman.internal`: the bridge
    /// gateway on Docker, loopback on builtin. `Ok(None)` when there is none,
    /// for example a Docker daemon in a virtual machine or on another host.
    /// Bounded well below a second; asks the runtime anew each time.
    fn host_access_address(&self) -> Result<Option<std::net::IpAddr>, EngineError> {
        Ok(None)
    }
    /// The daemon's shared terminal registry, carried through runtime wrappers.
    fn terminal_hub(&self) -> Option<Arc<crate::engine::terminal_hub::TerminalHub>> {
        None
    }
    /// Optional ownership prefix for auxiliary containers of this launch.
    fn container_name_prefix(&self) -> Option<&str> {
        None
    }

    /// Whether what this runtime is used for may still start containers. An
    /// error once the lease that it works under has ended.
    fn may_launch(&self) -> Result<(), EngineError> {
        Ok(())
    }

    /// Stable machine name for this runtime (e.g. "docker", "apple-containers",
    /// "builtin-experimental"). Used for log lines and config round-trips.
    fn runtime_name(&self) -> &'static str;

    /// Which backend this runtime is, as typed data for labels and launch
    /// metadata. `None` only for a runtime that is none of awman's backends
    /// (a test double); callers treat that as unknown, never as Docker.
    ///
    /// The default reads [`Self::runtime_name`], so a wrapper that forwards
    /// the name forwards the kind. The real runtimes answer from their backend.
    fn runtime_kind(&self) -> Option<crate::data::config::runtime::RuntimeKind> {
        crate::data::config::runtime::RuntimeKind::from_engine_name(self.runtime_name())
    }

    /// User-facing display name (e.g. "Docker", "Apple Containers",
    /// "Builtin runtime (experimental)").
    fn display_name(&self) -> &'static str;

    /// Static description of what this runtime can do (image acquisition,
    /// per-launch VM settings).
    fn capabilities(&self) -> &Capabilities;

    /// Whether this runtime requests the protected Git view's nested directory
    /// and file mounts. This is best-effort protection against changes to other
    /// worktrees. Guest privileges and host filesystem behavior also matter.
    /// Admission refuses writable Git launches on single-share runtimes.
    fn protected_git_view(&self) -> bool {
        false
    }

    /// Probe whether the underlying tooling is reachable. Times out on its own.
    fn is_available(&self) -> bool;

    /// Why the runtime is unreachable (`Ok` when reachable). Runtimes with a
    /// detailed probe override this; the default reports only the boolean.
    fn availability(&self) -> Result<(), EngineError> {
        if self.is_available() {
            Ok(())
        } else {
            Err(EngineError::Other(format!(
                "{} is not available",
                self.display_name()
            )))
        }
    }

    /// Construct a configured `AgentInstance` from typed options — the first
    /// half of the two-step build/run pattern (no spawn happens here).
    fn build(
        &self,
        options: ResolvedContainerOptions,
    ) -> Result<Box<dyn AgentInstance>, EngineError>;

    /// Enumerate handles for running agents created by this runtime.
    fn list_running(&self, session: &Session) -> Result<Vec<AgentHandle>, EngineError>;

    /// Same as list_running but session-less, for stats polling loops.
    fn list_running_all(&self) -> Result<Vec<AgentHandle>, EngineError>;

    /// Per-handle measured resource stats. A runtime that cannot measure an
    /// agent (stopped, or the probe failed) returns `Err`; callers present
    /// that as "not reported", never as zero.
    fn stats(&self, handle: &AgentHandle) -> Result<AgentStats, EngineError>;

    /// Stats for a running agent known only by name.
    ///
    /// Callers that hold a name but no `AgentHandle` — a view tracking a
    /// container the engine named for it — used to fabricate a handle with an
    /// empty image tag and `Utc::now()` for the start time, purely to satisfy
    /// the signature (WI 0114 F-16). The default does exactly that, once, in
    /// the layer that owns the handle type; a runtime whose stats call takes
    /// a name natively can override it.
    fn stats_by_name(&self, name: &str) -> Result<AgentStats, EngineError> {
        self.stats(&AgentHandle {
            id: name.to_string(),
            name: name.to_string(),
            image_tag: String::new(),
            started_at: awman_time::Utc::now(),
        })
    }

    /// Read an execution label from a runtime-owned resource, never its name alone.
    /// `AgentNotFound` when the resource has gone since it was listed.
    fn resource_label(
        &self,
        _handle: &AgentHandle,
        _key: &str,
    ) -> Result<Option<String>, EngineError> {
        Err(EngineError::NotImplemented("resource label inspection"))
    }

    /// Stop an agent and remove its container, within the request's one
    /// overall deadline. [`StopOutcome::Gone`] only when the runtime
    /// confirmed that the container no longer exists (already gone counts);
    /// [`StopOutcome::NotConfirmed`] means the agent may still be running.
    /// An error is a stop that could not be tried, such as a missing runtime
    /// CLI: nothing is known about the agent then either.
    ///
    /// When the runtime itself hangs, no code can promise "gone within N
    /// seconds": the answer is `NotConfirmed` at the deadline, and the hung
    /// call is killed or abandoned.
    fn stop(&self, handle: &AgentHandle, request: &StopRequest)
        -> Result<StopOutcome, EngineError>;

    /// Attach to an already-running agent this process did not start.
    ///
    /// Returns a `Box<dyn AgentInstance>` so the result flows into the same
    /// `run_with_frontend(Box<dyn AgentFrontend>) -> AgentExecution` path a
    /// freshly-built instance uses — `CliFrontend` and `TuiContainerProxy`
    /// both drive an attach session unchanged. The instance opens an
    /// attach session through the runtime's own channel; its execution never
    /// stops the target on grace-expiry, because this process does not own it.
    fn attach(&self, handle: &AgentHandle) -> Result<Box<dyn AgentInstance>, EngineError>;

    /// Enumerate running agents whose name starts with `prefix`. Every
    /// backend honours this: Docker `ps --filter name=`, Apple's client-side
    /// prefix predicate, the builtin runtime's sandbox list name filter. The
    /// name prefix is the one identity channel all backends share.
    fn list_running_with_name_prefix(&self, prefix: &str) -> Result<Vec<AgentHandle>, EngineError>;

    /// Agents in EVERY state (created and never started, running, paused,
    /// restarting, exited, dead) whose name starts with `prefix`. Cleanup
    /// uses this: the running list misses a container that was created and
    /// may still start. No default: a runtime that answered with its running
    /// agents would silently leave one behind.
    fn list_all_with_name_prefix(&self, prefix: &str) -> Result<Vec<AgentHandle>, EngineError>;

    /// Agents in every state that carry the label `key` with exactly `value`.
    /// `UnsupportedOnRuntime` when the runtime cannot tell.
    fn list_all_with_label(&self, key: &str, value: &str) -> Result<Vec<AgentHandle>, EngineError>;

    /// Stopped agents still present in the runtime (`awman agents ls -a`).
    /// Default: none. `ContainerRuntime` forwards to its backend (Apple's
    /// answers empty by design).
    fn list_stopped(&self) -> Result<Vec<AgentHandle>, EngineError> {
        Ok(Vec::new())
    }

    /// One agent in depth. The default is built from the handle and
    /// `stats()` (skipped for a stopped agent; a stats error becomes `None`,
    /// never zero), so every runtime works without an override.
    fn inspect(&self, handle: &AgentHandle) -> Result<AgentDetail, EngineError> {
        let running = self.list_running_all()?;
        let current = running.iter().find(|h| h.id == handle.id);
        let stopped = if current.is_none() {
            self.list_stopped()?
        } else {
            Vec::new()
        };
        let current = current
            .or_else(|| stopped.iter().find(|h| h.id == handle.id))
            .ok_or_else(|| EngineError::AgentNotFound {
                id: handle.id.clone(),
            })?;
        let is_running = running.iter().any(|h| h.id == handle.id);
        let stats = if is_running {
            self.stats(current)
        } else {
            Err(EngineError::Other("resource metrics unavailable".into()))
        };
        let mut detail = execution::default_detail(current, stats);
        detail.running = is_running;
        Ok(detail)
    }

    /// Whether [`Self::attach`] still reaches an agent after the process that
    /// launched it has exited. Docker: yes (`docker attach`). Apple: no (the
    /// launcher hosts the attach socket). Default: no.
    fn reattach_after_owner_exit(&self) -> bool {
        false
    }

    /// Remove only the observed stopped generation of an agent, with its
    /// execution owner. Backends without an atomic identity boundary refuse
    /// rather than delete by name. No default: a wrapper that inherited one
    /// would silently refuse what its inner runtime can do.
    fn remove_agent_checked(
        &self,
        handle: &AgentHandle,
        execution: &str,
    ) -> Result<(), EngineError>;

    /// Remove a stopped agent by id or name (`awman clean`). Returns an error
    /// when the runtime refuses, so callers can count per-item failures.
    fn remove_agent(&self, _id: &str) -> Result<(), EngineError> {
        Err(EngineError::UnsupportedOnRuntime {
            runtime: self.runtime_name(),
            operation: "agent removal",
        })
    }

    // ─── Agent environment preparation (F-40b) ───────────────────────────
    //
    // `ready`, `init` and the agent engine program against these instead of
    // holding a typed `Arc<ContainerRuntime>`. A wrapper or test double that
    // cannot perform an image operation answers
    // `EngineError::UnsupportedOnRuntime`, a typed "this runtime cannot"
    // rather than a panic or a silent `false`.

    /// Whether `tag` exists in this runtime's local image store.
    fn image_exists(&self, tag: &str) -> Result<bool, EngineError>;

    /// Execute `<pin.binary> --version` inside image `tag` and classify the
    /// answer (WI 0157). A runtime that cannot probe images reports
    /// `Unknown`, which never satisfies readiness as `Done` and never blocks
    /// a launch. No default: a wrapper that did not forward it would silently
    /// report `Unknown` for a runtime that can probe. Never runs a host
    /// binary.
    fn probe_agent_cli_version(
        &self,
        tag: &str,
        pin: &crate::engine::agent::definition::CliMajorRequirement,
    ) -> crate::engine::container::agent_version::CliVersionStatus;

    /// Read local image metadata without building, pulling or importing.
    /// Runtimes without an image store explicitly refuse this operation.
    fn inspect_image(
        &self,
        _tag: &str,
    ) -> Result<Option<crate::engine::container::runtime::ImageMetadata>, EngineError> {
        Err(EngineError::UnsupportedOnRuntime {
            runtime: self.runtime_name(),
            operation: "image inspection",
        })
    }
    fn list_images_by_repo(
        &self,
        _repo: &crate::data::image_inputs::RepoKey,
    ) -> Result<Vec<crate::engine::container::runtime::ImageMetadata>, EngineError> {
        Err(EngineError::UnsupportedOnRuntime {
            runtime: self.runtime_name(),
            operation: "image listing by repository",
        })
    }
    fn remove_image(&self, _reference: &str) -> Result<(), EngineError> {
        Err(EngineError::UnsupportedOnRuntime {
            runtime: self.runtime_name(),
            operation: "image removal",
        })
    }

    /// The `HOME` baked into `tag`'s image config, when the runtime can read
    /// it. `Ok(None)` means "image present, no `HOME` declared".
    fn image_home_dir(&self, tag: &str) -> Result<Option<String>, EngineError>;

    /// Build `tag` from `dockerfile` in `context`, streaming build output to
    /// `on_line`.
    fn build_image(
        &self,
        request: &crate::engine::container::BuildRequest,
        on_line: &mut dyn FnMut(&str),
    ) -> Result<(), EngineError>;

    /// Import an already-built image from an explicit source into this
    /// runtime's store. Only runtimes whose
    /// `capabilities().image_acquisition` is `Import` implement it.
    fn import_image(
        &self,
        _request: &ImageImportRequest,
        _sink: &mut dyn crate::data::message::UserMessageSink,
    ) -> Result<ImportedImage, EngineError> {
        Err(EngineError::UnsupportedOnRuntime {
            runtime: self.runtime_name(),
            operation: "image import",
        })
    }

    /// Import with a caller-owned cancellation signal. Build-only backends keep
    /// their existing unsupported result; importing backends override this.
    fn import_image_cancellable(
        &self,
        request: &ImageImportRequest,
        sink: &mut dyn crate::data::message::UserMessageSink,
        cancel: &crate::engine::oci::CancelToken,
    ) -> Result<ImportedImage, EngineError> {
        cancel.check()?;
        self.import_image(request, sink)
    }

    /// Import with the session's environment (registry credentials, proxy
    /// settings). No default: a wrapper that inherited one would drop the
    /// environment its inner runtime imports with.
    fn import_image_in(
        &self,
        request: &ImageImportRequest,
        env: &crate::data::config::env::EnvSnapshot,
        sink: &mut dyn crate::data::message::UserMessageSink,
        cancel: &crate::engine::oci::CancelToken,
    ) -> Result<ImportedImage, EngineError>;

    /// Content identity (digests, platform, source) of a cached image, when
    /// the runtime records one. `Ok(None)`: no identity is recorded, which
    /// is always the case for build runtimes.
    fn image_identity(&self, _tag: &str) -> Result<Option<ImageIdentity>, EngineError> {
        Ok(None)
    }

    /// Verify installed provenance using local metadata only. Unknown
    /// provenance is refused; this operation must never acquire an image.
    fn image_matches_source(&self, _request: &ImageImportRequest) -> Result<bool, EngineError> {
        Ok(false)
    }
}

/// What [`AgentRuntimeEngine::import_image`] should import.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImageImportRequest {
    /// awman's repository attribution. Local builds retain their baked-in
    /// inputs label; registry/archive imports use the acquired source digest.
    pub labels: BTreeMap<String, String>,
    /// The awman tag the image is stored under (`awman-<stem>-<agent>:latest`).
    pub tag: String,
    /// The explicit source. Never inferred from `tag`.
    pub source: ImageSourceSpec,
    /// The platform the image must match.
    pub platform: OciPlatform,
    /// Re-acquire even when an identity for `tag` is already cached.
    pub refresh: bool,
    /// The exact content produced by a local build, checked before cache
    /// publication or installation. Requires `refresh`.
    pub expected_built_identity: Option<crate::data::oci_identity::BuiltImageIdentity>,
    /// Immutable selector for export from the same source store. Docker uses
    /// the build's config digest (image ID), while the cache key and recorded
    /// identity keep the configured logical reference.
    pub immutable_export_selector: Option<String>,
    /// Registry host settings (`builtin.registries`) from the importing
    /// session's config, used for the pull itself. The same session value
    /// resolved the source, so resolution and pull never disagree.
    pub registries: BTreeMap<String, RegistryHostConfig>,
}

/// The result of a successful [`AgentRuntimeEngine::import_image`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImportedImage {
    pub tag: String,
    pub identity: ImageIdentity,
    /// The image config's `HOME`, when it declares one.
    pub home_dir: Option<String>,
    /// The image config's `User`, when it declares one.
    pub user: Option<String>,
}

/// Every value `runtime.kind` accepts, in `RuntimeSelection::ALL`
/// order. Quoted in the fatal invalid-runtime error so the user can see what
/// to fix the config to.
pub const VALID_RUNTIMES: &[&str] = &[
    RuntimeSelection::Docker.as_str(),
    RuntimeSelection::AppleContainers.as_str(),
    RuntimeSelection::BuiltinExperimental.as_str(),
];

/// Factory: pick the right runtime from the global config file's `runtime.kind`.
///
/// Reads the builtin runtime's settings from `global` and the process
/// environment only; a caller holding repo config uses [`detect_effective`].
pub fn detect(global: &ConfigFile) -> Result<Arc<ContainerRuntime>, EngineError> {
    let config = EffectiveConfig::from_files(
        global.clone(),
        ConfigFile::default(),
        FlagConfig::default(),
        Env::from_process(),
    )?;
    detect_effective(&config)
}

/// Factory: pick the right runtime based on the effective config.
///
/// - unset / blank / `"docker"` → `ContainerRuntime` with the Docker backend
/// - `"apple-containers"` → `ContainerRuntime` with the Apple backend
///   (macOS only)
/// - a retired runtime name never reaches here: the config key table
///   refuses it with the removal hint (WI 0157).
/// - `"builtin-experimental"` → `ContainerRuntime` with the builtin microVM
///   backend (released for macOS on Apple Silicon only), or
///   the precise reason it cannot run here (`BuiltinRuntimeUnavailable`,
///   `AmbientRuntimeOverride`). Never a fall back to another runtime.
///   Only the process-wide builtin settings (`BuiltinRuntimeSettings`) come
///   from `config`; each launch brings its own session's
///   `BuiltinLaunchSettings`.
/// - anything else → `EngineError::UnknownRuntime`. A misspelled runtime is
///   a fatal configuration error, never a silent fall back to Docker: the
///   user asked for an isolation model awman can't identify, and launching
///   agents under a different one than they configured is unsafe.
pub fn detect_effective(config: &EffectiveConfig) -> Result<Arc<ContainerRuntime>, EngineError> {
    let selection = config
        .runtime_selection()
        .map_err(|unknown| EngineError::UnknownRuntime {
            valid: match RuntimeSelection::hint_for(&unknown.0) {
                Some(hint) => format!("{} ({hint})", RuntimeSelection::valid_values()),
                None => RuntimeSelection::valid_values(),
            },
            value: unknown.0,
        })?;
    match selection {
        RuntimeSelection::Docker => Ok(ContainerRuntime::docker_handle(config.env().clone())),
        RuntimeSelection::AppleContainers => {
            if cfg!(target_os = "macos") {
                Ok(ContainerRuntime::apple_handle(config.env().clone()))
            } else {
                Err(EngineError::BackendUnsupportedOnPlatform {
                    backend: "apple-containers".into(),
                    platform: std::env::consts::OS.into(),
                })
            }
        }
        RuntimeSelection::BuiltinExperimental => {
            // Process-wide settings only: a repo whose per-launch `builtin`
            // settings are invalid (e.g. a widening network block) fails its
            // own launches, not runtime detection for the whole process.
            let resolved = config.builtin_process_settings()?;
            let settings = BuiltinRuntimeSettings::resolve(&resolved);
            Ok(Arc::new(ContainerRuntime::builtin(settings)?))
        }
    }
}
