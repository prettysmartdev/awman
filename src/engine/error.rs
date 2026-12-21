//! Layer 1 error type — `EngineError`.
//!
//! Wraps `DataError` for failures bubbling up from Layer 0. Higher layers
//! wrap `EngineError` in their own error types; Layer 1 does not depend on
//! higher-layer errors.

use std::path::PathBuf;

use thiserror::Error;

use crate::data::config::image_source::ImageSourceKind;
use crate::data::error::DataError;
use crate::engine::oci::resolve::ImageBuildGuidance;

/// The failed merge behind [`EngineError::MergeFailed`].
#[derive(Debug, Clone, PartialEq, Eq, Error)]
#[error("merge of '{branch}' into the checkout at {git_root} failed: `{command}` exited {exit_code}; worktree kept at {worktree_path}")]
pub struct MergeFailedDetail {
    pub branch: String,
    pub worktree_path: PathBuf,
    pub git_root: PathBuf,
    /// The exact command that failed, as a user would type it.
    pub command: String,
    pub exit_code: i32,
    /// stdout then stderr of that command, trimmed.
    pub output: String,
}

/// The stage of an image preparation that [`EngineError::ImageStageFailed`]
/// names.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ImageStage {
    /// Building the image into its source store.
    Build,
    /// Acquiring the image from its source and installing it.
    Import,
    /// The image cannot be imported as configured (a single-image default
    /// source asked for another agent's image, say).
    Refused,
    /// Preparation finished, but the runtime has no image under the tag.
    Missing,
}

/// Retry classification assigned by an image source before diagnostics are formatted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ImageRetryClass {
    Transient,
    Permanent,
}

#[derive(Debug, Error)]
pub enum EngineError {
    #[error("this session belongs to a project but the launch carries no project workspace plan")]
    ProjectPlanMissing,
    /// A checkout whose Git layout has no supported protected view (WI 0148).
    /// Refused before any agent starts; nothing is repaired.
    #[error("unsupported Git layout for {path}: {reason}")]
    UnsupportedGitLayout {
        path: std::path::PathBuf,
        reason: String,
    },
    /// A runtime without the nested mounts needed for writable Git checkouts.
    #[error("runtime `{runtime}` cannot protect Git worktree metadata for {path}. Select a runtime with nested mounts or a non-Git directory.")]
    ProtectedGitViewUnsupported {
        runtime: String,
        path: std::path::PathBuf,
    },
    /// A container or saved run whose Git protection identity is missing or
    /// differs from the current plan. Never reused, migrated or repaired.
    #[error("{subject} was created without the current Git metadata protection; stop and recreate it (the checkout at {checkout} is kept)")]
    GitProtectionMismatch {
        subject: String,
        checkout: std::path::PathBuf,
    },
    #[error("project prompt cannot be delivered to {agent}: {reason}")]
    ProjectPromptUndeliverable { agent: String, reason: String },
    #[error("agent {agent} cannot access the required project directories")]
    ProjectAgentDirsUnsupported { agent: String },
    /// A custom definition that opted out of named projects (WI 0142 §3a):
    /// refused before anything is prepared, for every named-project launch.
    #[error("agent '{agent}' is not available in named projects: its definition {definition} sets workspace.projects = false; remove that line (or set it to true) and approve the definition again, or launch outside a project, or select another agent")]
    AgentProjectsDisabled { agent: String, definition: String },
    #[error("skill_delivery_unsupported: agent '{agent}' cannot receive {}: its definition sets no settings.skills_dir. Remove the overlay, or set settings.skills_dir in the agent definition.", if requested.is_empty() { "skill(*)".to_string() } else { requested.iter().map(|name| format!("skill({name})")).collect::<Vec<_>>().join(", ") })]
    SkillDeliveryUnsupported {
        agent: String,
        requested: Vec<String>,
    },
    #[error("skill_destination_conflict: agent '{agent}' delivers skills to ~/{skills_dir} (settings.skills_dir), which {} its settings directory ~/{settings_dir} (settings.host_dir); read-only skills would hide the writable settings. Set settings.skills_dir to a separate directory, or to one nested inside the settings directory (for example \"{settings_dir}/skills\").", if *contains { "contains" } else { "is" })]
    SkillDestinationConflict {
        agent: String,
        skills_dir: String,
        settings_dir: String,
        contains: bool,
    },
    #[error(transparent)]
    ProjectWorkspace(#[from] crate::data::project::ProjectWorkspaceError),
    #[error("agent '{agent}' cannot resume: {reason}")]
    NativeResumeUnsupported { agent: String, reason: String },
    /// The exec transport ended without a trustworthy process exit status.
    /// Only a confirmed stop permits workflow recovery in a fresh container.
    #[error("builtin exec stream closed or failed before reporting exit status: {reason}")]
    ExecutionStreamFailed { reason: String, stopped: bool },

    #[error(transparent)]
    Data(#[from] DataError),

    #[error("io error at {path}: {source}")]
    Io {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },

    #[error("git operation failed: {0}")]
    Git(String),

    /// A local probe exhausted its process budget; this is not evidence of a
    /// transport failure and must never itself authorize another push attempt.
    #[error("git operation failed: local Git operation timed out; check Git configuration and local system load before retrying")]
    GitLocalTimeout,

    /// Host Git transport: the remote refused the credentials. Never
    /// retried; the command layer reports `failure.stage: "git_auth"`,
    /// `failure.code: "git_auth_failed"`.
    #[error("{message}")]
    GitAuth {
        operation: String,
        remote: String,
        message: String,
    },

    /// Host Git transport: no response from the remote (connect, reset,
    /// timeout). The only class a lease push retries.
    #[error("{message}")]
    GitTransport {
        operation: String,
        remote: String,
        message: String,
    },

    /// Host Git transport: the remote answered and refused the operation
    /// (non-fast-forward, protected branch, hook). Never retried.
    #[error("{message}")]
    GitRejected {
        operation: String,
        remote: String,
        message: String,
    },

    /// A `git merge` (or the squash merge's commit) exited non-zero. Carries
    /// the exact command and its output so the merge-fix agent's prompt and
    /// the frontend can show what failed. Conflicts and failures that never
    /// touched the index both land here. Boxed to keep `EngineError` small.
    #[error("{0}")]
    MergeFailed(Box<MergeFailedDetail>),

    /// A setup merge of `origin/<merge_ref>` hit conflicts; the merge was aborted and the
    /// clone is back at the pre-merge HEAD.
    #[error("merge of origin/{merge_ref} conflicts in: {}", conflicting_paths.join(", "))]
    MergeRefConflict {
        merge_ref: String,
        conflicting_paths: Vec<String>,
    },

    /// A Docker or Apple Containers CLI backend failure. Builtin-runtime and
    /// image-builder failures have their own variants: this one exits 3
    /// ("container runtime unavailable"), which is wrong for them.
    #[error("container backend error: {0}")]
    Container(String),
    #[error("agent {id} no longer exists")]
    AgentNotFound { id: String },

    /// The live owner's local attach endpoint has not been published yet.
    /// Only startup-aware callers may retry this typed readiness result.
    #[error("agent terminal for {id} is still starting")]
    AgentTerminalStarting { id: String },

    #[error("sandbox backend error: {0}")]
    Sandbox(String),

    #[error("agent '{agent}' does not support ACP (Agent Client Protocol) launch mode")]
    AcpUnsupported { agent: String },

    #[error("ACP protocol error: {0}")]
    Acp(String),

    /// An ACP queue that must not wait (control traffic, pending requests,
    /// or an unbounded runtime stream) exceeded its budget. The session is
    /// cancelled; nothing was silently dropped.
    #[error("ACP {queue} queue exceeded its budget; the session was cancelled")]
    AcpOverflow { queue: &'static str },

    #[error(
        "runtime {runtime} was given {got}-paradigm options; \
         this indicates a Layer 2 dispatch bug"
    )]
    OptionVariantMismatch { runtime: String, got: &'static str },

    #[error("image not found: '{image}'. Run `make build` or build the base image manually.")]
    ContainerImageNotFound { image: String },

    #[error("conflicting container options: {0}")]
    ConflictingOptions(String),

    #[error("missing required container option: {0}")]
    MissingRequiredOption(String),

    #[error("container option {option} is not supported by backend {backend}")]
    OptionNotSupportedByBackend { option: String, backend: String },

    #[error("backend {backend} is not supported on platform {platform}")]
    BackendUnsupportedOnPlatform { backend: String, platform: String },

    #[error(
        "runtime.kind=sbx is disabled in this awman release: the Docker Sandboxes runtime has not passed native qualification yet; choose runtime.kind docker, apple or builtin. Track https://github.com/prettysmartdev/awman/issues/86"
    )]
    SbxRuntimeDisabled,

    // ── Docker Sandboxes (`sbx`) runtime failures (WI 0086) ───────────────
    //
    // All of these stop a launch or `awman ready` before the agent starts.
    // None of them falls back to another runtime.
    /// The installed `sbx` client is older than awman supports or is a
    /// version known not to work.
    #[error(
        "Docker Sandboxes CLI {found} is not supported by awman (needs {minimum} or newer); upgrade sbx, for example 'brew upgrade docker/tap/sbx'"
    )]
    SbxCliIncompatible { found: String, minimum: String },

    /// `sbx --version` printed nothing awman could read as a version.
    #[error("could not read the Docker Sandboxes CLI version from 'sbx --version' ({raw})")]
    SbxCliVersionUnreadable { raw: String },

    /// An existing sandbox was not created from the kit this launch needs.
    /// awman never removes it; the text tells the user how to do so safely.
    #[error(
        "sandbox '{sandbox}' cannot be reused: {reason}.\n\
         awman will not remove it for you. To continue:\n  \
         1. Save anything you need from inside the sandbox. Files in {workspace} are on this machine and are kept;\n     \
         agent conversations, logins and other files in the sandbox home are deleted with the sandbox.\n  \
         2. Remove it:  sbx rm {sandbox}\n  \
         3. Run the command again; awman creates a new sandbox with the current kit."
    )]
    SbxSandboxStale {
        sandbox: String,
        reason: String,
        workspace: String,
    },

    /// Another awman session holds the per-sandbox launch lock.
    #[error(
        "sandbox '{sandbox}' is already in use by another awman session; wait for it to finish or stop it"
    )]
    SbxSandboxBusy { sandbox: String },

    /// The per-launch policy could not be applied and verified, so the agent
    /// was never started.
    #[error(
        "could not apply the launch policy to sandbox '{sandbox}': {detail}. The agent was not started."
    )]
    SbxPolicyApplyFailed { sandbox: String, detail: String },

    #[error(
        "invalid runtime '{value}' in global config ($HOME/.awman/config.json); \
         valid values: {valid}"
    )]
    UnknownRuntime { value: String, valid: String },

    #[error("invalid advance action: {0}")]
    InvalidAdvanceAction(String),

    #[error("workflow state schema version {found} is newer than supported version {supported}")]
    UnsupportedWorkflowSchemaVersion { found: u32, supported: u32 },

    #[error("workflow resume incompatible: {0}")]
    WorkflowResumeIncompatible(String),

    #[error(
        "plan mode is not supported by agent {agent}: it declares no native plan or read-only \
         starting mode; launch without --plan (--read-only-workspace alone still protects the \
         workspace)"
    )]
    PlanModeUnsupported { agent: String },

    /// The agent has a native plan mode, but this launch route cannot
    /// deliver it (WI 0070). Refused before anything is prepared.
    #[error("agent '{agent}' cannot start in its native plan mode on the {route} route: {reason}")]
    NativePlanRouteUnsupported {
        agent: String,
        route: &'static str,
        reason: String,
    },

    /// A provider selector, environment value or setting contradicts the
    /// requested native plan mode (WI 0070). Never resolved by
    /// last-argument-wins.
    #[error("agent '{agent}': {selector} (from {origin}) contradicts --plan: {reason}")]
    AgentModeConflict {
        agent: String,
        selector: String,
        origin: &'static str,
        reason: String,
    },

    /// A permission mode (or mode combination) this agent cannot honour;
    /// refused before anything is prepared.
    #[error("{reason}")]
    AgentModeUnsupported {
        agent: String,
        mode: &'static str,
        reason: String,
    },

    #[error(
        "agent image build requires the project base image first ({tag}); run `awman ready --build`"
    )]
    AgentRequiresProjectImage { tag: String },

    #[error("network error: {0}")]
    Network(String),

    /// Internal acquisition failure. The retry loop uses `retry`, never the
    /// redacted diagnostic. Acquisition exposes the existing `Network` error
    /// once its retry policy is finished.
    #[error("network error: {diagnostic}")]
    ImageSourceFailure {
        retry: ImageRetryClass,
        diagnostic: String,
    },

    #[error("auth error: {0}")]
    Auth(String),

    #[error("invalid configuration: {0}")]
    Config(String),

    #[error("{0}")]
    HostSettingsBudget(Box<crate::data::host_settings_report::HostSettingsBudgetExceeded>),

    #[error("host settings copy was cancelled")]
    HostSettingsCopyCancelled,

    /// A provider setup interaction is required before an unattended task.
    #[error("{message}")]
    AntigravitySetupRequired { message: String },

    /// An agent's host settings could not be delivered.
    #[error("{agent} host settings (~/{relative}): {source}")]
    HostSettings {
        agent: String,
        relative: String,
        source: Box<EngineError>,
    },

    /// A host entry the copy's security contract refuses (security.md "Host
    /// settings delivery"), named with the reason and the fix.
    #[cfg(unix)]
    #[error("{} {reason}", path.display())]
    HostEntryRefused {
        path: std::path::PathBuf,
        #[source]
        reason: crate::data::fs::safe_tree::StableReadError,
    },

    #[error(
        "container runtime '{binary}' not found on PATH; {}",
        container_runtime_install_hint(binary)
    )]
    ContainerRuntimeUnavailable { binary: String },

    #[error("failed to download Dockerfile for agent '{agent}': {message}")]
    AgentDockerfileDownloadFailed { agent: String, message: String },

    #[error("agent image build failed for agent '{agent}' (exit code {exit_code})\n{output}")]
    AgentImageBuildFailed {
        agent: String,
        exit_code: i32,
        output: String,
    },

    #[error("image build for tag '{tag}' exited with code {exit_code}\n{output}")]
    ImageBuildExitNonzero {
        tag: String,
        exit_code: i32,
        output: String,
    },

    /// A custom definition's image failed: the cause, then the definition's
    /// `[image]` install steps to check.
    #[error(
        "{source}\nCheck [image] in {}: smoke binary '{binary}' must be on PATH. Install steps:\n{}",
        definition.display(),
        install.iter().map(|step| format!("  {step}")).collect::<Vec<_>>().join("\n")
    )]
    CustomAgentImageFailed {
        source: Box<EngineError>,
        definition: PathBuf,
        binary: String,
        install: Vec<String>,
    },

    /// A setup root's project base image did not build.
    #[error("the project base image {tag} could not be built: {source}")]
    BaseImageBuildFailed {
        tag: String,
        source: Box<EngineError>,
    },

    /// A session image that was not installed could not be built, so there
    /// is no image to fall back to. `agent` is `None` for the project base.
    /// The text is one bounded line naming why (the last build output line).
    #[error(
        "failed to build {}: {}",
        match agent {
            Some(agent) => format!("agent image {tag} for '{agent}'"),
            None => format!("project image {tag}"),
        },
        crate::engine::agent::image_freshness::failure_reason(source)
    )]
    ImageBuildFailed {
        tag: String,
        agent: Option<String>,
        source: Box<EngineError>,
    },

    /// Preparing a run could not establish what is installed under `tag`:
    /// an unreadable image is neither fresh nor safely reusable, so the run
    /// fails closed rather than treating it as absent or current.
    #[error(
        "could not verify image {tag} for this run ({source}); check that the container runtime \
         is reachable and try again"
    )]
    ImageUnverifiable {
        tag: String,
        source: Box<EngineError>,
    },

    /// A stage of preparing `agent`'s image (`tag`; the base image of the
    /// family when `agent` is `None`) failed or was refused. `reason` is
    /// that stage's one-line diagnostic, as its progress row showed it.
    #[error(
        "{} {}: {reason}",
        match stage {
            ImageStage::Build => "failed to build",
            ImageStage::Import => "failed to import",
            ImageStage::Refused => "cannot import",
            ImageStage::Missing => "cannot use",
        },
        match agent {
            Some(agent) => format!("image for agent '{agent}' ({tag})"),
            None => format!("base image {tag}"),
        }
    )]
    ImageStageFailed {
        agent: Option<String>,
        tag: String,
        stage: ImageStage,
        reason: String,
    },

    /// `agent`'s image (`tag`) has no usable source in configuration. The
    /// text names the configuration keys and files that give it one.
    #[error("{guidance}")]
    ImageSourceMissing {
        agent: String,
        tag: String,
        guidance: String,
    },

    /// Building a session's images needs its project Dockerfile.
    #[error("no project Dockerfile at {}; cannot build {tag}", path.display())]
    ProjectDockerfileMissing { path: PathBuf, tag: String },

    /// A Dockerfile-backed agent has no recipe to build its image from.
    #[error(
        "agent '{agent}' has no Dockerfile (expected {}); run `awman ready --agent {agent}` to \
         generate it",
        path.display()
    )]
    AgentDockerfileMissing { agent: String, path: PathBuf },

    /// A build recipe or its ignore file could not be read, or its content
    /// cannot be staged: agent-writable setup is read bounded, as a regular
    /// file, never through a link or a reparse point in any component.
    #[error("build recipe {} cannot be used: {source}", path.display())]
    ImageRecipeUnusable {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },

    /// A generated agent recipe could not be written below its root.
    #[error("cannot write agent recipe {}: {source}", path.display())]
    AgentRecipeUnwritable {
        path: PathBuf,
        #[source]
        source: crate::data::fs::repo_tree::RepoTreeError,
    },

    /// A write or read below a setup root refused or failed.
    #[error(transparent)]
    RepoTree(#[from] crate::data::fs::repo_tree::RepoTreeError),

    /// A final local Docker source condition (stopped, unreadable or invalid
    /// socket), out of the generic I/O carrier it is detected in.
    #[error(transparent)]
    LocalDockerUnavailable(#[from] crate::engine::oci::docker_engine::LocalDockerUnavailable),

    // ── squad daemon lifecycle (WI 0113 F-02) ─────────────────────────────
    //
    // `SquadSupervisor` and `SquadDaemonEngine` live at Layer 1 and must not
    // reach for `CommandError`. Layer 2 maps these through the existing
    // `From<EngineError> for CommandError` impl, so the user-facing text is
    // unchanged from when the supervisor lived one layer up.
    #[error(
        "squad requires a container runtime. The configured runtime \"{runtime}\" cannot mount \
         squad's task directories or run workflow setup/teardown steps. Set runtime to \
         \"docker\" or \"apple-containers\" to use squad."
    )]
    SquadRuntimeUnsupported { runtime: String },

    /// A conflicting daemon already holds the machine. Typed separately from a
    /// startup failure so a frontend can report a conflict as a conflict
    /// without matching on the message text (WI 0113 F-04).
    #[error("{0}")]
    SquadDaemonConflict(String),

    #[error("{0}")]
    SquadDaemonStartup(String),

    #[error("{0}")]
    SquadDaemonUnreachable(String),

    #[error("not implemented: {0}")]
    NotImplemented(&'static str),

    /// A paradigm-specific operation the active runtime does not provide —
    /// a local image probe against the sandbox tier, for instance. Typed
    /// rather than `NotImplemented` so a caller can tell "this runtime
    /// cannot" from "awman has not built this yet" (F-40b).
    #[error(
        "{operation} is not supported on the {runtime} runtime; \
         change `runtime` in the global config to one that provides it"
    )]
    UnsupportedOnRuntime {
        runtime: &'static str,
        operation: &'static str,
    },

    /// The image's user has no home awman can know (a non-root user without
    /// an absolute `HOME`; on builtin, also none in `/etc/passwd`), so awman
    /// cannot know where the agent reads its settings and credentials.
    #[error(
        "image {image} has no absolute effective HOME for its user: set \
         `ENV HOME=/path` in its Dockerfile and rebuild it"
    )]
    ImageHomeUnknown { image: String },

    // ── Remote HTTP transport (WI 0114 F-28) ──────────────────────────────
    // The strings match `CommandError`'s twins exactly: Layer 2 maps these
    // onto them in `From<EngineError> for CommandError`, so a transport
    // failure reads and exits the same whether it surfaced from the engine
    // or from a Layer 2 client of the squad gateway.
    #[error("remote request timed out")]
    RemoteTimeout,

    #[error("remote connection refused: {0}")]
    RemoteConnectionRefused(String),

    #[error("remote returned HTTP {status}: {body}")]
    RemoteHttpStatus { status: u16, body: String },

    #[error("malformed SSE event from remote: {0}")]
    MalformedSseEvent(String),

    #[error("remote transport error: {0}")]
    RemoteTransport(String),

    /// The remote's stream violated the protocol in a way reconnecting would
    /// only repeat (an SSE frame over the size limit).
    #[error("remote protocol error: {0}")]
    RemoteProtocol(String),

    // ── Builtin runtime and image acquisition (WI 0119) ───────────────────
    //
    // The image-source fields are named `source_kind`, not `source`: thiserror
    // treats a field called `source` as the wrapped error.
    /// The builtin microVM runtime cannot run here: built without it, an
    /// unsupported platform, no hypervisor access, a missing entitlement.
    /// Layer 2 treats it like an unreachable Docker daemon.
    #[error("the builtin runtime is unavailable: {reason}")]
    BuiltinRuntimeUnavailable { reason: String },

    #[error(
        "the builtin runtime refuses to start while {variable} is set: it would \
         replace awman's embedded runtime. Unset {variable} and retry."
    )]
    AmbientRuntimeOverride { variable: String },

    /// A final workspace or Git mount does not fit the session's authorized
    /// mount boundary. Refused before any container or VM exists.
    #[error(
        "refusing to launch: the mount {} is outside this session's authorized workdir {} \
         ({reason}). Create a new session for the directory you intend to mount.",
        path.display(),
        authority_root.display()
    )]
    MountOutsideAuthority {
        path: PathBuf,
        authority_root: PathBuf,
        reason: String,
    },

    /// A restored session whose mount authority is missing or no longer
    /// granted by the current policy. Code: `mount_authority_revalidation_required`.
    #[error(
        "mount_authority_revalidation_required: this session's workdir authorization could not \
         be revalidated ({reason}); close it and create a new session"
    )]
    MountAuthorityRevalidationRequired { reason: String },

    /// A launch carries an allowed- or disallowed-tools list but the agent
    /// declares no flag to deliver it. Every runtime refuses the launch:
    /// silently dropping a tool restriction is the less safe outcome.
    #[error(
        "invalid configuration: this agent declares no {restriction}-tools flag, so its \
         {restriction}-tools list cannot be applied; awman refuses to launch it without the \
         restriction. Remove the {restriction}-tools list or use an agent that supports it."
    )]
    ToolRestrictionFlagMissing { restriction: ToolRestriction },

    /// A `--yolo` launch would carry the configured `yoloDisallowedTools`
    /// list, but this agent (or this runtime's delivery path for it) has no
    /// way to enforce a disallowed-tools list. Refused like
    /// [`Self::ToolRestrictionFlagMissing`], with the config key named so the
    /// user knows where the list came from.
    #[error(
        "invalid configuration: yoloDisallowedTools ({}) is set, but agent '{agent}' has no way \
         to enforce a disallowed-tools list here, so awman refuses to launch it with --yolo. \
         Use an agent that supports it (claude), run without --yolo, or clear the list for this \
         repository with `awman config set yoloDisallowedTools \"\"`.",
        tools.join(", ")
    )]
    YoloDisallowedToolsUnsupported { agent: String, tools: Vec<String> },

    #[error("{source_kind} image source is not supported: {reason}")]
    UnsupportedImageSource {
        source_kind: ImageSourceKind,
        reason: String,
    },

    #[error("{source_kind} image source is blocked: {reason}")]
    ImageSourceBlocked {
        source_kind: ImageSourceKind,
        reason: String,
    },

    /// No source is configured for an image. The guidance follows the
    /// image's builder selection, so it never says the builtin runtime
    /// cannot build when its builder is on.
    #[error("no image source is configured for '{}': {guidance}", guidance.tag)]
    ImageSourceUnconfigured { guidance: Box<ImageBuildGuidance> },

    #[error("digest mismatch for '{reference}': expected {expected}, got {actual}")]
    ImageDigestMismatch {
        reference: String,
        expected: String,
        actual: String,
    },

    #[error("platform mismatch for '{reference}': wanted {wanted}, found {found}")]
    ImagePlatformMismatch {
        reference: String,
        wanted: String,
        found: String,
    },

    #[error("image archive {path} rejected: {reason}")]
    ImageArchiveRejected { path: PathBuf, reason: String },

    #[error("not enough disk space at {path}: {needed} bytes needed, {available} bytes available")]
    InsufficientDiskSpace {
        path: PathBuf,
        needed: u64,
        available: u64,
    },

    #[error("the {runtime} runtime cannot honour {request}: {reason}")]
    UnsupportedResourceRequest {
        runtime: &'static str,
        request: String,
        reason: String,
    },

    #[error(
        "socket path {path} is longer than the {limit}-byte limit; configure a shorter \
         builtin state directory"
    )]
    SocketPathTooLong { path: PathBuf, limit: usize },

    #[error(
        "builtin runtime worker protocol mismatch: expected {expected}, found {found}; \
         stop running agents started by an older awman and retry"
    )]
    WorkerProtocolMismatch { expected: String, found: String },

    /// The whole state directory was created under another protocol, so no
    /// agent in it can be listed or stopped by this awman. Builtin VMs do not
    /// outlive the awman that launched them, so recovery is: quit that awman,
    /// then retire the directory.
    #[error(
        "builtin runtime worker protocol mismatch: the builtin state directory {} was \
         created with protocol {found}, but this awman uses {expected}. Quit any older awman \
         still running agents from it, then move or delete that directory (or set \
         builtin.stateDir to a new one) and run `awman ready` to re-import images",
        state_dir.display()
    )]
    BuiltinCatalogMismatch {
        expected: String,
        found: String,
        state_dir: PathBuf,
    },

    /// The state directory can be upgraded in place from protocol `found`,
    /// but a session of the older awman that created it may still be alive
    /// (it holds a sandbox lifecycle lock, an image lease or the image-import
    /// lock). Nothing was changed, or the attempt was rolled back.
    #[error(
        "the builtin state directory {} was created by an older awman (protocol {found}) \
         that is still running or launching agents, or importing or removing an image, from \
         it; quit that older awman, then retry so this awman can upgrade the directory in place",
        state_dir.display()
    )]
    BuiltinCatalogUpgradeBlocked { state_dir: PathBuf, found: String },

    /// An earlier in-place upgrade left a catalog backup behind, and nothing
    /// proves that restoring it is safe: it may not be a complete awman
    /// backup, or the catalog was never migrated. The backup may be the only
    /// good copy of something, so it is never overwritten or removed.
    #[error(
        "cannot upgrade the builtin state directory {} from protocol {found}: a catalog backup \
         from an earlier, interrupted upgrade already exists at {}, and awman cannot prove it is \
         safe to restore automatically. If db/ still holds your catalog, move the backup aside \
         and retry; if db/ is missing or empty, restore it from the backup first",
        state_dir.display(),
        backup.display()
    )]
    BuiltinCatalogBackupExists {
        state_dir: PathBuf,
        found: String,
        backup: PathBuf,
    },

    /// A builtin handle outlived its sandbox: the name was reused by a newer
    /// launch, so acting on the old handle would hit the replacement.
    #[error("builtin agent {name} was replaced by a newer sandbox with the same name")]
    BuiltinAgentReplaced { name: String },

    // ── Builtin runtime and builder failures (WI 0126 F1) ─────────────────
    //
    // Typed so every frontend renders the same guidance and the exit code
    // follows the failure: none of these is "Docker is missing" (exit 3).
    /// The host is not a released builtin target.
    #[error(
        "the builtin runtime is unavailable: the experimental builtin runtime is only \
         available on macOS on Apple Silicon (macos/aarch64) and Linux x86_64 with KVM \
         in this release; this host is \
         {os}/{arch}. Choose another runtime (docker, apple-containers or \
         docker-sbx-experimental)"
    )]
    BuiltinTargetUnreleased { os: String, arch: String },

    /// The attach endpoint of a builtin agent is gone: only the awman that
    /// launched it can attach.
    #[error(
        "cannot attach to {name}: no live attach endpoint ({detail}); the launching awman must \
         remain alive, and reattachment after its exit is unsupported"
    )]
    BuiltinAttachUnavailable { name: String, detail: String },

    #[error("builtin image {image} is not imported; run `awman ready` to import it")]
    BuiltinImageNotImported { image: String },

    #[error("builtin image {image} needs preparation for the configured source; run `awman ready` before launching it")]
    BuiltinImageNeedsPreparation { image: String },

    #[error("the synchronous builtin runtime API cannot wait under a current-thread Tokio handle; use a multi-thread Tokio runtime for builtin launches")]
    BuiltinBlockingContextUnsupported,

    #[error(
        "a builtin sandbox for agent '{name}' already exists; stop or remove it (`awman clean`) \
         or choose another name"
    )]
    BuiltinSandboxExists { name: String },

    /// A cached-only acquisition found no cached copy.
    #[error("image '{tag}' is not in the builtin image cache ({source_desc}); run `awman ready` to import it")]
    ImageNotCached { tag: String, source_desc: String },

    /// The configured source does not hold the image.
    #[error("image '{reference}' was not found in {location}")]
    SourceImageNotFound { reference: String, location: String },

    #[error("Apple Containers `{route}` failed ({code}): {message}")]
    AppleImageStoreFailed {
        route: String,
        code: String,
        message: String,
    },

    #[error("Apple Containers image '{reference}' is missing content required for {platform} ({detail}). Rebuild or re-pull that image in Apple Containers, then retry the import. If `builtin.builder.enabled` is true, `awman ready --build` can rebuild it")]
    AppleImageContentMissing {
        reference: String,
        platform: String,
        detail: String,
    },

    #[error("image acquisition was cancelled")]
    ImageAcquisitionCancelled,

    #[error("image build timed out")]
    ImageBuildTimedOut,

    /// The source-matched image builder cannot be used at all.
    #[error("the {builder} image builder is unavailable: {detail}")]
    BuilderUnavailable { builder: String, detail: String },

    /// The source-matched image builder ran but its result cannot be used.
    #[error("{0}")]
    ImageBuilder(BuilderFailure),

    // ── agent definitions (WI 0130) ──────────────────────────────────────
    /// unknown agent 'foo'; first-party: claude, codex, …; custom: pi (repo);
    /// define one with: awman new agent foo — followed by one line per note.
    #[error("{}", render_unknown_agent(name, first_party, custom, notes))]
    UnknownAgent {
        name: String,
        first_party: Vec<String>,
        /// Pre-rendered `"<name> (<scope>)"` entries.
        custom: Vec<String>,
        notes: Vec<String>,
    },

    /// `<path>: <problem>`, one line per problem.
    #[error("{}", render_definition_problems(path, problems))]
    AgentDefinitionInvalid {
        path: PathBuf,
        problems: Vec<String>,
    },

    #[error(
        "agent definition '{name}' ({}) has not been approved for this repo; run 'awman ready --agent {name}' interactively to review it",
        path.display()
    )]
    AgentDefinitionUntrusted {
        name: String,
        path: PathBuf,
        sha256: String,
    },

    #[error(
        "custom agent '{name}' runs only on container runtimes (runtime.kind docker, apple or builtin); '{runtime}' is not supported for custom agents yet"
    )]
    CustomAgentRuntimeUnsupported { name: String, runtime: String },
    /// A command-layer error met inside the engine (the workflow step
    /// factory, a launch audit, a setup hook), kept with its type: Layer 1
    /// cannot name the caller's error type. `From<CommandError>` builds it,
    /// and `CommandError::from` hands the command error back unchanged.
    #[error(transparent)]
    Caller(Box<dyn std::error::Error + Send + Sync + 'static>),
    #[error("{0}")]
    Other(String),
}

/// Why a source-matched image build or inspection could not be used.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum BuilderFailure {
    #[error("Docker returned an unreadable image inspection: {detail}")]
    UnreadableInspection { detail: String },

    #[error("{builder} could not identify its image store (exit {exit_code})")]
    ImageStoreUnknown { builder: String, exit_code: i32 },

    #[error("{builder} did not report its image store; cannot verify the image ID")]
    ImageStoreUnreported { builder: String },

    #[error("{builder} reported an unreadable image store: {detail}")]
    ImageStoreUnreadable { builder: String, detail: String },

    #[error("{builder} could not inspect {reference} (exit {exit_code}): {output}")]
    InspectFailed {
        builder: String,
        reference: String,
        exit_code: i32,
        output: String,
    },

    #[error("{builder} returned no image inspection for {reference}")]
    InspectionMissing { builder: String, reference: String },

    #[error(
        "{builder} reported image {image_id} for {reference}, but inspecting it returned a \
         different image"
    )]
    BuiltImageChanged {
        builder: String,
        image_id: String,
        reference: String,
    },

    #[error(
        "{builder} stored the build of {reference} as a multi-platform index; awman needs a \
         single {platform} image to verify the import"
    )]
    MultiPlatformOutput {
        builder: String,
        reference: String,
        platform: String,
    },

    #[error(
        "{builder} reported image {image_id} for {reference}, but it is not a {platform} image \
         in that store"
    )]
    BuiltImageMissing {
        builder: String,
        image_id: String,
        reference: String,
        platform: String,
    },

    #[error("Apple builder did not report a verifiable output manifest digest")]
    AppleManifestUnreported,

    #[error("Apple builder produced no inspectable image")]
    AppleImageMissing,

    #[error("Apple image {reference} changed between build and source-store inspection")]
    AppleImageChanged { reference: String },

    #[error("create build receipt: {detail}")]
    ImageIdFileCreate { detail: String },

    #[error("read build receipt: {detail}")]
    ImageIdFileRead { detail: String },

    #[error("invalid Docker build receipt: {detail}")]
    ImageIdFileInvalid { detail: String },

    #[error(
        "the Docker builder `default` for {endpoint} uses the `{driver}` driver, which does not \
         store images in that Engine; awman builds only with the `docker` driver"
    )]
    UnsupportedBuildxDriver { endpoint: String, driver: String },

    #[error(
        "{builder} cannot build with BuildKit: `docker buildx` is missing or broken. awman builds \
         images only with BuildKit, never the classic builder; install the Docker Buildx plugin \
         (part of Docker Desktop; the `docker-buildx-plugin` package on Linux) and retry"
    )]
    BuildKitUnavailable { builder: String },

    #[error("`docker buildx inspect default` failed for {endpoint} (exit {exit_code}): {output}")]
    BuildxInspectFailed {
        endpoint: String,
        exit_code: i32,
        output: String,
    },

    #[error("project base image {tag} changed after its build")]
    BaseImageChanged { tag: String },
}

/// Render [`EngineError::UnknownAgent`].
fn render_unknown_agent(
    name: &str,
    first_party: &[String],
    custom: &[String],
    notes: &[String],
) -> String {
    let custom = if custom.is_empty() {
        "(none)".to_string()
    } else {
        custom.join(", ")
    };
    let mut out = format!(
        "unknown agent '{name}'; first-party: {}; custom: {custom}; define one with: awman new agent {name}",
        first_party.join(", ")
    );
    for note in notes {
        out.push('\n');
        out.push_str(note);
    }
    out
}

/// Render [`EngineError::AgentDefinitionInvalid`].
fn render_definition_problems(path: &std::path::Path, problems: &[String]) -> String {
    // Problems quote untrusted keys and paths: never let one reach a terminal raw.
    use crate::data::config::agent_definition::escape_for_display;
    let path = escape_for_display(&path.display().to_string());
    problems
        .iter()
        .map(|p| format!("{path}: {}", escape_for_display(p)))
        .collect::<Vec<_>>()
        .join("\n")
}

/// The shared SBX contract's error is a sandbox failure (contract §10.3).
impl From<crate::engine::agent::sbx_contract::SbxContractError> for EngineError {
    fn from(error: crate::engine::agent::sbx_contract::SbxContractError) -> Self {
        EngineError::Sandbox(error.0)
    }
}

impl From<crate::data::config::agent_definition::AgentDefinitionInvalid> for EngineError {
    fn from(e: crate::data::config::agent_definition::AgentDefinitionInvalid) -> Self {
        EngineError::AgentDefinitionInvalid {
            path: e.path,
            problems: e.problems,
        }
    }
}

/// Which tool restriction a [`EngineError::ToolRestrictionFlagMissing`] names.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToolRestriction {
    Allowed,
    Disallowed,
}

impl std::fmt::Display for ToolRestriction {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            ToolRestriction::Allowed => "allowed",
            ToolRestriction::Disallowed => "disallowed",
        })
    }
}

/// What to install when a container CLI is missing: the runtime that binary
/// belongs to, not always Docker.
fn container_runtime_install_hint(binary: &str) -> &'static str {
    let name = std::path::Path::new(binary)
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or(binary);
    match name {
        "container" => "install Apple Containers and retry",
        "docker" | "docker.exe" => "install Docker and retry",
        _ => "install it and retry",
    }
}

impl EngineError {
    /// Stable classification retained when a worker or command wraps this cause.
    pub fn code(&self) -> &str {
        match self {
            Self::HostSettingsBudget(_) => {
                crate::data::host_settings_report::HOST_SETTINGS_BUDGET_EXCEEDED
            }
            Self::HostSettingsCopyCancelled => "cancelled",
            Self::AntigravitySetupRequired { .. } => "antigravity_setup_required",
            Self::ImageAcquisitionCancelled => "cancelled",
            Self::ImageUnverifiable { .. } => "image_unverifiable",
            Self::ImageBuildFailed { .. }
            | Self::AgentImageBuildFailed { .. }
            | Self::BaseImageBuildFailed { .. }
            | Self::CustomAgentImageFailed { .. }
            | Self::ImageBuildExitNonzero { .. }
            | Self::ImageBuilder(_)
            | Self::ImageStageFailed {
                stage: ImageStage::Build,
                ..
            } => "image_build_failed",
            Self::ImageStageFailed { .. } => "image_preparation_failed",
            Self::ImageBuildTimedOut => "image_build_timed_out",
            Self::UnknownAgent { .. } => "unknown_agent",
            Self::AgentDefinitionUntrusted { .. } => "agent_untrusted",
            Self::AgentModeConflict { .. } => "agent_mode_conflict",
            Self::AgentModeUnsupported { .. } => "agent_mode_unsupported",
            Self::AgentProjectsDisabled { .. } => "agent_projects_disabled",
            Self::SkillDeliveryUnsupported { .. } => "skill_delivery_unsupported",
            Self::SkillDestinationConflict { .. } => "skill_destination_conflict",
            Self::UnsupportedGitLayout { .. } => "unsupported_git_layout",
            Self::ProtectedGitViewUnsupported { .. } => "protected_git_view_unsupported",
            Self::GitProtectionMismatch { .. } => "git_protection_mismatch",
            e if e.is_native_capability_unavailable() => "native_capability_unavailable",
            Self::Data(e) => e.refusal_code().unwrap_or("internal"),
            _ => "internal",
        }
    }

    pub fn stage(&self) -> &'static str {
        if self.is_image_failure()
            || matches!(
                self,
                Self::ImageAcquisitionCancelled | Self::ImageBuildTimedOut
            )
        {
            "setup"
        } else if self.is_native_capability_unavailable()
            || matches!(
                self,
                Self::HostSettingsBudget(_)
                    | Self::AntigravitySetupRequired { .. }
                    | Self::UnknownAgent { .. }
                    | Self::AgentDefinitionUntrusted { .. }
                    | Self::AgentModeConflict { .. }
                    | Self::AgentModeUnsupported { .. }
                    | Self::AgentProjectsDisabled { .. }
                    | Self::SkillDeliveryUnsupported { .. }
                    | Self::SkillDestinationConflict { .. }
                    | Self::UnsupportedGitLayout { .. }
                    | Self::ProtectedGitViewUnsupported { .. }
                    | Self::GitProtectionMismatch { .. }
            )
            || matches!(self, Self::Data(e) if e.refusal_code().is_some())
        {
            "preflight"
        } else {
            "step"
        }
    }

    /// The process exit code for this failure, per the classes in
    /// `aspec/uxui/cli.md`: 3 only when a Docker or Apple Containers CLI
    /// backend is missing or failing, 2 for input/runtime refusals, 4 for missing
    /// agents, and 1 for other engine failures. It
    /// lives beside `Display` so every frontend reads the same mapping, and
    /// is exhaustive on purpose: a new variant must pick its class here.
    pub fn exit_code(&self) -> u8 {
        match self {
            // A referenced agent that does not exist is "resource missing",
            // the same class as a vanished agent container.
            EngineError::ImageAcquisitionCancelled | EngineError::HostSettingsCopyCancelled => 130,
            EngineError::HostSettingsBudget(_) | EngineError::AntigravitySetupRequired { .. } => 2,
            EngineError::AgentNotFound { .. } | EngineError::UnknownAgent { .. } => 4,
            EngineError::Container(_) | EngineError::ContainerRuntimeUnavailable { .. } => 3,
            EngineError::UnknownRuntime { .. }
            | EngineError::SbxRuntimeDisabled
            // An unsupported `sbx` client is a host-setup refusal, like a
            // disabled runtime: the user changes their install, not awman.
            | EngineError::SbxCliIncompatible { .. }
            | EngineError::SbxCliVersionUnreadable { .. }
            // A stale or busy sandbox refuses the launch before the agent
            // starts; the user acts (remove, wait) and retries.
            | EngineError::SbxSandboxStale { .. }
            | EngineError::SbxSandboxBusy { .. }
            | EngineError::AgentDefinitionUntrusted { .. }
            | EngineError::CustomAgentRuntimeUnsupported { .. }
            // A contradictory or unsupported mode selection is invalid usage
            // (WI 0070), refused before anything is prepared.
            | EngineError::AgentModeConflict { .. }
            | EngineError::AgentModeUnsupported { .. }
            // A definition that opted out of named projects: choose another
            // agent or session (WI 0142 §3a).
            | EngineError::AgentProjectsDisabled { .. }
            | EngineError::SkillDeliveryUnsupported { .. }
            | EngineError::SkillDestinationConflict { .. }
            // Protected Git view refusals (WI 0148): the user changes the
            // runtime, the layout or recreates the container.
            | EngineError::UnsupportedGitLayout { .. }
            | EngineError::ProtectedGitViewUnsupported { .. }
            | EngineError::GitProtectionMismatch { .. } => 2,
            // A workflow definition the user must fix is invalid usage; any
            // other Layer 0 failure is an engine failure.
            EngineError::Data(e) => e.exit_code(),
            // Every other engine failure, including a refused or failed
            // in-place catalog upgrade (never "Docker is missing", 3) and a
            // failed sandbox policy apply.
            EngineError::ProjectPlanMissing
            | EngineError::ProjectPromptUndeliverable { .. }
            | EngineError::ProjectAgentDirsUnsupported { .. }
            | EngineError::ProjectWorkspace(..)
            | EngineError::NativeResumeUnsupported { .. }
            | EngineError::ExecutionStreamFailed { .. }
            | EngineError::Io { .. }
            | EngineError::Git(..)
            | EngineError::GitLocalTimeout
            | EngineError::GitAuth { .. }
            | EngineError::GitTransport { .. }
            | EngineError::GitRejected { .. }
            | EngineError::MergeFailed(..)
            | EngineError::MergeRefConflict { .. }
            | EngineError::AgentTerminalStarting { .. }
            | EngineError::Sandbox(..)
            | EngineError::AcpUnsupported { .. }
            | EngineError::Acp(..)
            | EngineError::AcpOverflow { .. }
            | EngineError::OptionVariantMismatch { .. }
            | EngineError::ContainerImageNotFound { .. }
            | EngineError::ConflictingOptions(..)
            | EngineError::MissingRequiredOption(..)
            | EngineError::OptionNotSupportedByBackend { .. }
            | EngineError::BackendUnsupportedOnPlatform { .. }
            | EngineError::SbxPolicyApplyFailed { .. }
            | EngineError::InvalidAdvanceAction(..)
            | EngineError::UnsupportedWorkflowSchemaVersion { .. }
            | EngineError::WorkflowResumeIncompatible(..)
            | EngineError::PlanModeUnsupported { .. }
            | EngineError::NativePlanRouteUnsupported { .. }
            | EngineError::AgentRequiresProjectImage { .. }
            | EngineError::Network(..)
            | EngineError::ImageSourceFailure { .. }
            | EngineError::Auth(..)
            | EngineError::Config(..)
            | EngineError::HostSettings { .. }
            | EngineError::AgentDockerfileDownloadFailed { .. }
            | EngineError::AgentImageBuildFailed { .. }
            | EngineError::ImageBuildExitNonzero { .. }
            | EngineError::CustomAgentImageFailed { .. }
            | EngineError::BaseImageBuildFailed { .. }
            | EngineError::RepoTree(..)
            | EngineError::LocalDockerUnavailable(..)
            | EngineError::SquadRuntimeUnsupported { .. }
            | EngineError::SquadDaemonConflict(..)
            | EngineError::SquadDaemonStartup(..)
            | EngineError::SquadDaemonUnreachable(..)
            | EngineError::NotImplemented(..)
            | EngineError::UnsupportedOnRuntime { .. }
            | EngineError::ImageHomeUnknown { .. }
            | EngineError::RemoteTimeout
            | EngineError::RemoteConnectionRefused(..)
            | EngineError::RemoteHttpStatus { .. }
            | EngineError::MalformedSseEvent(..)
            | EngineError::RemoteTransport(..)
            | EngineError::RemoteProtocol(..)
            | EngineError::BuiltinRuntimeUnavailable { .. }
            | EngineError::AmbientRuntimeOverride { .. }
            | EngineError::MountOutsideAuthority { .. }
            | EngineError::MountAuthorityRevalidationRequired { .. }
            | EngineError::ToolRestrictionFlagMissing { .. }
            | EngineError::YoloDisallowedToolsUnsupported { .. }
            | EngineError::UnsupportedImageSource { .. }
            | EngineError::ImageSourceBlocked { .. }
            | EngineError::ImageSourceUnconfigured { .. }
            | EngineError::ImageDigestMismatch { .. }
            | EngineError::ImagePlatformMismatch { .. }
            | EngineError::ImageArchiveRejected { .. }
            | EngineError::InsufficientDiskSpace { .. }
            | EngineError::UnsupportedResourceRequest { .. }
            | EngineError::SocketPathTooLong { .. }
            | EngineError::WorkerProtocolMismatch { .. }
            | EngineError::BuiltinCatalogMismatch { .. }
            | EngineError::BuiltinCatalogUpgradeBlocked { .. }
            | EngineError::BuiltinCatalogBackupExists { .. }
            | EngineError::BuiltinAgentReplaced { .. }
            | EngineError::BuiltinTargetUnreleased { .. }
            | EngineError::BuiltinAttachUnavailable { .. }
            | EngineError::BuiltinImageNotImported { .. }
            | EngineError::BuiltinImageNeedsPreparation { .. }
            | EngineError::BuiltinBlockingContextUnsupported
            | EngineError::BuiltinSandboxExists { .. }
            | EngineError::ImageNotCached { .. }
            | EngineError::SourceImageNotFound { .. }
            | EngineError::AppleImageStoreFailed { .. }
            | EngineError::AppleImageContentMissing { .. }
            | EngineError::ImageBuildTimedOut
            | EngineError::BuilderUnavailable { .. }
            | EngineError::ImageBuilder(..)
            | EngineError::AgentDefinitionInvalid { .. }
            | EngineError::Caller(..)
            | EngineError::Other(..) => 1,
            #[cfg(unix)]
            EngineError::HostEntryRefused { .. } => 1,
            // An image that did not become ready is an ordinary engine
            // failure: the runtime answered (a missing or failing runtime CLI
            // is `Container`/`ContainerRuntimeUnavailable`, 3).
            EngineError::ImageBuildFailed { .. }
            | EngineError::ImageUnverifiable { .. }
            | EngineError::ImageStageFailed { .. }
            | EngineError::ImageSourceMissing { .. }
            | EngineError::ProjectDockerfileMissing { .. }
            | EngineError::AgentDockerfileMissing { .. }
            | EngineError::ImageRecipeUnusable { .. }
            | EngineError::AgentRecipeUnwritable { .. } => 1,
        }
    }

    /// Whether this error, returned while making an agent image ready, is a
    /// failure to provide the image (its recipe, base, build, source,
    /// import or verification), as opposed to a cancellation, a definition
    /// or trust refusal, or a runtime outage.
    pub fn is_image_failure(&self) -> bool {
        matches!(
            self,
            EngineError::AgentRequiresProjectImage { .. }
                | EngineError::ContainerImageNotFound { .. }
                | EngineError::ImageSourceFailure { .. }
                | EngineError::AgentDockerfileDownloadFailed { .. }
                | EngineError::AgentImageBuildFailed { .. }
                | EngineError::ImageBuildExitNonzero { .. }
                | EngineError::CustomAgentImageFailed { .. }
                | EngineError::BaseImageBuildFailed { .. }
                | EngineError::ImageBuildFailed { .. }
                | EngineError::ImageUnverifiable { .. }
                | EngineError::ImageStageFailed { .. }
                | EngineError::ImageSourceMissing { .. }
                | EngineError::ProjectDockerfileMissing { .. }
                | EngineError::AgentDockerfileMissing { .. }
                | EngineError::ImageRecipeUnusable { .. }
                | EngineError::AgentRecipeUnwritable { .. }
                | EngineError::UnsupportedImageSource { .. }
                | EngineError::ImageSourceBlocked { .. }
                | EngineError::ImageSourceUnconfigured { .. }
                | EngineError::ImageDigestMismatch { .. }
                | EngineError::ImagePlatformMismatch { .. }
                | EngineError::ImageArchiveRejected { .. }
                | EngineError::BuiltinImageNotImported { .. }
                | EngineError::BuiltinImageNeedsPreparation { .. }
                | EngineError::ImageNotCached { .. }
                | EngineError::SourceImageNotFound { .. }
                | EngineError::AppleImageStoreFailed { .. }
                | EngineError::AppleImageContentMissing { .. }
                | EngineError::ImageBuildTimedOut
                | EngineError::BuilderUnavailable { .. }
                | EngineError::ImageBuilder(_)
        )
    }

    /// A requested native plan mode this agent or route cannot deliver (WI
    /// 0070): no native plan at all, an unsupported route, or PR #71's
    /// interactive `--model` fallback refusal of `--plan`.
    pub fn is_native_capability_unavailable(&self) -> bool {
        matches!(
            self,
            EngineError::NativeResumeUnsupported { .. }
                | EngineError::PlanModeUnsupported { .. }
                | EngineError::NativePlanRouteUnsupported { .. }
                | EngineError::AgentModeUnsupported { mode: "plan", .. }
        )
    }

    pub fn io(path: impl Into<PathBuf>, source: std::io::Error) -> Self {
        EngineError::Io {
            path: path.into(),
            source,
        }
    }
}

/// Run a Layer 0 operation that polls a `check` hook, with the hook driven by
/// an engine-level check (cancellation, deadline). When the hook stops the
/// operation, the engine error that stopped it is returned as-is rather than
/// the placeholder `DataError` that carried the stop through Layer 0.
pub(crate) fn run_checked<T>(
    mut check: impl FnMut() -> Result<(), EngineError>,
    op: impl FnOnce(&mut dyn FnMut() -> Result<(), DataError>) -> Result<T, DataError>,
) -> Result<T, EngineError> {
    let mut stopped = None;
    let result = op(&mut || {
        check().map_err(|e| {
            stopped = Some(e);
            DataError::Other("operation stopped".into())
        })
    });
    match (result, stopped) {
        (_, Some(e)) => Err(e),
        (result, None) => result.map_err(EngineError::from),
    }
}

#[cfg(test)]
mod sbx_error_tests {
    use super::EngineError;

    #[test]
    fn sbx_refusals_have_their_exit_classes_and_actionable_text() {
        let incompatible = EngineError::SbxCliIncompatible {
            found: "0.52.1".into(),
            minimum: "0.53.0".into(),
        };
        assert_eq!(incompatible.exit_code(), 2);
        assert!(incompatible
            .to_string()
            .contains("brew upgrade docker/tap/sbx"));
        assert_eq!(
            EngineError::SbxCliVersionUnreadable { raw: "x".into() }.exit_code(),
            2
        );
        let stale = EngineError::SbxSandboxStale {
            sandbox: "awman-1-claude".into(),
            reason: "it was not created by this awman".into(),
            workspace: "/w".into(),
        };
        assert_eq!(stale.exit_code(), 2);
        let text = stale.to_string();
        assert!(text.contains("sbx rm awman-1-claude"), "{text}");
        assert!(text.contains("awman will not remove it"), "{text}");
        assert!(text.contains("Files in /w are on this machine"), "{text}");
        assert_eq!(
            EngineError::SbxSandboxBusy {
                sandbox: "s".into()
            }
            .exit_code(),
            2
        );
        let apply = EngineError::SbxPolicyApplyFailed {
            sandbox: "s".into(),
            detail: "d".into(),
        };
        assert_eq!(apply.exit_code(), 1);
        assert!(apply.to_string().ends_with("The agent was not started."));
        let disabled = EngineError::SbxRuntimeDisabled.to_string();
        assert!(disabled.contains("issues/86"), "{disabled}");
        assert!(!disabled.contains("v0.14"), "{disabled}");
    }
}
