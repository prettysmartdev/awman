//! Layer 2 error type — `CommandError`.
//!
//! Wraps `EngineError` (Layer 1) and `DataError` (Layer 0) for failures
//! bubbling up from below. Layer 3 wraps `CommandError` in its own
//! user-facing presentation; Layer 2 does not depend on Layer 3 errors.

use std::path::PathBuf;

use crate::data::host_settings_report::HostSettingsBudgetFailure;
use thiserror::Error;

use crate::data::project::ProjectErrorCode;

use crate::data::error::DataError;
use crate::engine::error::EngineError;

#[derive(Debug, Error)]
#[error("{message}")]
pub struct ProjectOpErrorData {
    pub code: ProjectErrorCode,
    pub message: String,
}

/// A remote failure retains unfamiliar codes and the exact wire exit value.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
#[error("{message}")]
pub struct RelayedError {
    pub code: String,
    pub exit_code: i32,
    pub message: String,
    /// A failure's structured detail ([`CommandError::details`]), carried so a
    /// relayed CLI prints the same machine-readable failure as a local one.
    pub details: Option<serde_json::Value>,
}

#[derive(Debug, Error)]
pub enum CommandError {
    #[error(transparent)]
    Relayed(#[from] RelayedError),
    #[error("{message}")]
    Startup {
        message: String,
        #[source]
        source: Box<CommandError>,
    },
    #[error("queue checkout: {0}")]
    QueueCheckout(#[source] crate::data::worker::queue::PickError),
    #[error("queue pick: {0}")]
    QueuePick(#[source] crate::data::worker::queue::PickError),
    #[error("Capacity was saved to {} and remains saved, but could not be applied: {reason}. Retry applying it with `awman daemon api --raw POST /v1/config/reload`, then retry the command.", path.display())]
    CapacitySavedNotApplied { path: PathBuf, reason: String },
    #[error(
        "project not found: {name}; run `awman project list` and select an existing name or ID"
    )]
    ProjectNotFound { name: String },
    #[error("project {name} unavailable ({code}): {reason}; ask the local owner to inspect it with `awman project show {}`, resolve the reported problem, then retry", crate::command::project::actions::shell_quote(name))]
    ProjectUnavailable {
        name: String,
        code: ProjectErrorCode,
        reason: String,
    },
    #[error("project {name} needs metadata approval; ask the local owner to run `awman project approve {}` to review its bindings and setup source before approving", crate::command::project::actions::shell_quote(name))]
    ProjectNeedsApproval { name: String },
    #[error("project {name} changed; review its latest bindings and settings with `awman project show {}`, then retry", crate::command::project::actions::shell_quote(name))]
    ProjectRevisionConflict { name: String },
    #[error("project binding {slug} is unauthorized: {reason}; choose a directory this caller is allowed to use, or ask the local owner to review the project")]
    ProjectBindingUnauthorized { slug: String, reason: String },
    #[error("project binding {slug} unavailable: {reason}; restore access to the configured checkout, or have the local owner correct its binding and review the project again")]
    ProjectBindingUnavailable { slug: String, reason: String },
    #[error("selected {setup_source} setup is missing or inaccessible: {missing:?}; restore the listed files and directory permissions, then run `awman ready --project NAME` to prepare its selected setup")]
    ProjectSetupMissing {
        setup_source: &'static str,
        missing: Vec<String>,
    },
    #[error("project setup requires project-owned setup; set the project's setup source to its own folder with `awman project edit NAME --setup-source project`, or run `awman ready --project NAME` to prepare its current setup")]
    ProjectSetupNotProjectOwned,
    #[error("runtime {runtime} cannot mount a project workspace; select a runtime that supports named projects, such as Docker or builtin, and restart awman if the runtime setting changed")]
    ProjectRuntimeUnsupported { runtime: String },
    /// A workflow `repo`/`repos` selector or an entry's overlays reach a
    /// repository the entry may not use.
    #[error("workflow: {location}: {reason}")]
    WorkflowRepoScope { location: String, reason: String },
    /// A worker lease's workflow refused by the lease policy (setup or
    /// teardown phases, an overlay the lease was not granted).
    #[error("{reason}")]
    LeaseWorkflowRefused { reason: String },
    /// `agents.launchMode: acp` with `agents.acpFallback: error`, for a
    /// workflow agent that has no ACP.
    #[error("{label}: agent '{agent}' does not support ACP; run workflows over stdio with `awman config set agents.launchMode stdio`, or let agents without ACP fall back to stdio with `awman config set agents.acpFallback stdio`")]
    WorkflowAcpFallbackRefused { label: String, agent: String },
    /// `agents.launchMode: acp` for a workflow agent that supports ACP:
    /// workflow steps run over stdio, because the workflow engine owns each
    /// step's execution, which ACP's driver would need to own.
    #[error("{label}: agent '{agent}' supports ACP, but ACP launch mode is not yet supported for workflow steps; run the agent over ACP with `awman chat` or `awman exec prompt`, or run workflows over stdio with `awman config set agents.launchMode stdio`")]
    WorkflowAcpUnsupported { label: String, agent: String },
    /// Agents a workflow launches that have no project Dockerfile.
    #[error("{context} references agents with no Dockerfile in the project:\n{}Run init for each missing agent before retrying:\n{}", agents.iter().map(|a| format!("  - \"{a}\" (expected .awman/Dockerfile.{a})\n")).collect::<String>(), agents.iter().map(|a| format!("  awman init --agent {a}")).collect::<Vec<_>>().join("\n"))]
    AgentDockerfilesMissing {
        context: &'static str,
        agents: Vec<String>,
    },
    /// Two keys of a configured agent pool (`key_label`) name the same agent
    /// once case is folded.
    #[error("{key_label} contains keys {first:?} and {second:?} that both refer to agent {agent:?} after case folding; remove one so model lists are not ambiguously merged: `awman config set {key_label}.{second} \"\"`")]
    AgentPoolKeysCollide {
        key_label: &'static str,
        first: String,
        second: String,
        agent: String,
    },
    /// A repository's configured agent pool (`key_label`) names agents with
    /// no Dockerfile in it; `available` are the agents that have one.
    #[error("{key_label} references agents that have no Dockerfile in this repo: [{}].\nAvailable agents: [{}].\nRun init for each missing agent before retrying:\n{}\nOr remove it from the pool: {}", agents.join(", "), available.join(", "), agents.iter().map(|a| format!("  awman init --agent {a}")).collect::<Vec<_>>().join("\n"), agents.iter().map(|a| format!("`awman config set {key_label}.{a} \"\"`")).collect::<Vec<_>>().join(", "))]
    AgentPoolDockerfilesMissing {
        key_label: &'static str,
        agents: Vec<String>,
        available: Vec<String>,
    },
    /// A configured default leader (read from `origin`, the key and the
    /// layer that set it) is not `agent::model`; `fix` is the command that
    /// rewrites the value the run reads.
    #[error("{origin}: invalid value {value:?} ({reason}); expected agent::model; {fix}")]
    DefaultLeaderInvalid {
        origin: String,
        value: String,
        reason: String,
        fix: String,
    },
    /// A squad task names no leader agent and nothing configures one. The
    /// fixes write the task's own config file, which the run always reads
    /// (`--global` sets it for every task).
    #[error("squad task {task} has no leader agent; set the task's agent with `awman squad edit {task}`, or configure one with `awman config set workflows.dynamic.defaultLeader <agent::model> --task {task}` or `awman config set agents.default <agent> --task {task}` (`--global` instead of `--task {task}` sets it for every task)")]
    SquadLeaderMissing { task: String },
    /// A squad task's own agent is not a valid agent name.
    #[error("squad task {task} names agent {agent:?}, which is invalid ({reason}); set a valid agent with `awman squad edit {task}`")]
    SquadTaskAgentInvalid {
        task: String,
        agent: String,
        reason: String,
    },
    /// A squad directory task's workspace is not the image context its
    /// images are built from.
    #[error("squad task {task}: its workspace {} is not its image context {}; remove the task with `awman squad remove {task}` and add it again with `awman squad add`", workspace.display(), context.display())]
    SquadTaskContextMismatch {
        task: String,
        workspace: PathBuf,
        context: PathBuf,
    },
    /// A custom non-Git squad task's legacy recipes cannot be moved into its
    /// task image context safely; `detail` names the recipe and what to copy.
    #[error("{detail} Run the task again with `awman squad trigger {task}`.")]
    SquadLegacyRecipesRefused { task: String, detail: String },
    /// A squad run's image preparation failed with a build whose output is
    /// in `build_log`; `error` is the failure, whose class, code and stage
    /// this error reports.
    #[error("{error} (build log: {})", build_log.display())]
    SquadImagePreparationFailed {
        error: Box<CommandError>,
        build_log: PathBuf,
    },
    /// A squad directory task's run uses an agent whose image was not
    /// prepared from its task-owned recipes before the leader ran.
    #[error("agent '{agent}' has no image prepared for this run: add its recipe at {} (or add the agent to the task's pool with `awman config set workflows.dynamic.agentsToModels.{agent} <model> --task {task}`) and run the task again with `awman squad trigger {task}`", recipe.display())]
    SquadAgentImageNotPrepared {
        task: String,
        agent: String,
        recipe: PathBuf,
    },
    /// The leader spent its repair budget; `error` is the last refusal,
    /// whose class and code this error reports.
    #[error("leader agent failed to produce a valid workflow.toml after {attempts} repair attempts; last error: {error}; file is at {}", path.display())]
    WorkflowRepairExhausted {
        attempts: usize,
        path: PathBuf,
        error: Box<CommandError>,
    },
    /// The configured `workflows.dynamic.defaultLeader` (named by `origin`)
    /// is unavailable; `error` is the refusal, whose class and code this
    /// error reports, and `fix` how to choose another leader (for the run,
    /// or for a squad task).
    #[error("{error}\nThe leader is set by {origin}; {fix}.")]
    LeaderConfigured {
        origin: String,
        fix: String,
        error: Box<CommandError>,
    },
    /// A squad task in a named project cannot run its generated workflow.
    #[error("squad task {task} belongs to a named project, and squad cannot run a project task's generated workflow; remove it with `awman squad remove {task}` and add it again outside the project with `awman squad add`")]
    SquadProjectWorkflowUnsupported { task: String },
    /// The user aborted a dynamic workflow at its leader step (the
    /// leader's Workflow Control Board `[a]`).
    #[error("dynamic workflow aborted during the leader step")]
    DynamicLeaderAborted,
    /// The dynamic leader reported a problem (`blocked`/`error`) it did not
    /// recover from, or awman could not wait for it.
    #[error("dynamic workflow leader failed: {reason}; choose another leader for this run with `awman exec workflow --dynamic --leader <agent::model>`")]
    DynamicLeaderFailed { reason: String },
    /// The dynamic leader exited with `code` without writing its workflow
    /// (bad credentials, a refused flag).
    #[error("dynamic workflow leader agent exited with code {code} without writing its workflow; choose another leader for this run with `awman exec workflow --dynamic --leader <agent::model>`")]
    DynamicLeaderExited { code: i32 },
    #[error("invalid leader verdict: {reason}")]
    LeaderVerdictInvalid { reason: String },
    #[error("{reason}")]
    LeaderProceedRefused { reason: String },
    #[error("project prompt cannot be delivered to {agent}: {reason}; select an agent with project support, such as Claude, Codex or Copilot")]
    ProjectPromptUndeliverable { agent: String, reason: String },
    #[error("agent {agent} cannot access the required project directories; select an agent with project support, such as Claude, Codex or Copilot")]
    ProjectAgentDirsUnsupported { agent: String },
    #[error("this session belongs to a project but has no project workspace plan; start a new session in the project and retry; if it persists, report this error with the awman version")]
    ProjectPlanMissing,
    #[error("context(project) requires a named project; pass --project NAME to a command that supports it")]
    ProjectContextScope,
    #[error("observers cannot mutate projects; ask the local owner to make the change with `awman project` on the machine that owns the project")]
    ProjectObserverForbidden,
    #[error("project missing or changed on target: {reason}; ask the target's local owner to restore or review the project, then submit a fresh request")]
    ProjectRemoteMissing { reason: String },
    #[error("project work-server leases are unsupported; run the task directly in the named project instead of pulling it as a work-server lease")]
    ProjectLeaseUnsupported,
    #[error("project {name} is in use ({sessions} sessions); finish or cancel its active runs and close all of its sessions, including idle ones, before closing or deleting the project")]
    ProjectInUse { name: String, sessions: usize },
    #[error("writable plain-directory binding {slug} cannot be isolated; use a Git checkout for this binding or choose a run without worktree isolation")]
    ProjectWorktreePlainDirectory { slug: String },
    #[error("{0}")]
    Project(ProjectOpErrorData),
    /// A project-owned setup could not provide the selected agent's image.
    /// The message names the project and its fix; the engine's typed error
    /// (build, staging, verification or missing recipe) is the source and
    /// carries the detail.
    #[error("project {name}: the selected agent image is unavailable: {source}; prepare it with `awman ready --project {quoted} --build`", quoted = crate::command::project::actions::shell_quote(.name))]
    ProjectAgentImageUnavailable {
        name: String,
        source: Box<EngineError>,
    },

    /// The user declined a pending custom agent definition's review.
    #[error("agent definition '{agent}' was not approved; review it again with `awman ready --agent {agent}`")]
    AgentDefinitionDeclined { agent: String },

    /// An authoring command that writes to the workspace (an in-place edit,
    /// a local work item or a new repository artifact) under a read-only
    /// workspace mount.
    #[error("{command} writes to the workspace, which is mounted read-only here; run it where the workspace is writable")]
    AuthoringWorkspaceReadOnly { command: String },

    /// A creation's seed file already exists; nothing was overwritten.
    #[error("{} already exists; choose another name, or edit the existing file with `awman edit`", path.display())]
    SeedExists { path: PathBuf },

    /// A repository write refused to follow a link or replace a non-file.
    #[error(transparent)]
    RepoTree(#[from] crate::data::fs::repo_tree::RepoTreeError),

    #[error("`{key}` is fixed for this awman process (running with {bound}; requested {requested}). Restart awman with `--set {key}={requested}` (for example `awman --set {key}={requested}` or `awman daemon start --set {key}={requested}`), or change the global config and restart.")]
    ProcessScopedSetting {
        key: String,
        bound: String,
        requested: String,
    },
    #[error("settings profile busy: {0}; run 'awman agents profile close <NAME> --agent <agent>' after cancelling its command")]
    SettingsProfileBusy(String),
    #[error("native session not found in this profile")]
    NativeSessionNotFound,
    /// An interrupted run's history cannot be proven free of secrets.
    #[error("conversation {id} cannot be resumed: {reason}")]
    CredentialsChanged { id: String, reason: &'static str },
    #[error("owner-local profile access required")]
    ProfileOwnerRequired,
    #[error(transparent)]
    Edit(#[from] crate::command::commands::edit::EditError),
    #[error(transparent)]
    Engine(EngineError),

    /// Waiting for a started agent failed; never an absent, successful exit.
    #[error("runtime wait failed: {0}")]
    RuntimeWaitFailed(#[source] EngineError),

    /// A Default session's linked worktree needs its repository's Git
    /// directory mounted, which this runtime cannot do.
    #[error("the {runtime} runtime cannot mount a linked worktree's Git directory; run without --worktree, --branch or --pr, or select a runtime that can, such as Docker, with `awman config set runtime.kind docker`")]
    WorktreeGitMountUnsupported { runtime: String },

    /// The agent's output did not finish draining, so its settings profile
    /// withheld the run's history.
    #[error("output_incomplete: profile history withheld")]
    ProfileOutputIncomplete,

    /// WI 0070: a request that is well-formed but not admissible as
    /// sent (`invalid_request`, usage exit 2 / HTTP 400).
    #[error("invalid request: {0}")]
    InvalidRequest(String),

    /// WI 0165: a host settings copy over its budget with no decision
    /// available (`host_settings_budget_exceeded`, exit 2).
    #[error("{}", .0.message)]
    HostSettingsBudget(Box<HostSettingsBudgetFailure>),

    /// WI 0070: the selected agent/route lacks a native facility (409).
    #[error("native capability unavailable: {0}")]
    NativeCapabilityUnavailable(String),

    /// WI 0070: an automation execution's primary asynchronous failure
    /// (`startup_timeout`, `delivery_unknown`, `agent_turn_failed`, …).
    #[error("{code}: {message}")]
    AutomationFailed {
        code: String,
        message: String,
        automation: Option<Box<crate::data::automation_records::CommandAutomationResult>>,
        /// The last turn's native-confirmed answer, if any (never an
        /// ordinary output candidate).
        final_message: Option<String>,
    },

    #[error(transparent)]
    Data(DataError),

    // ── Dispatch / catalogue ─────────────────────────────────────────────
    /// `suggestions` are full command paths the catalogue considers near
    /// misses for what was typed, nearest first, and may be empty. They are
    /// filled by whoever detects the unknown command — the catalogue knows
    /// the command list, and a frontend must not (WI 0114 F-43). A frontend
    /// chooses how to render them; it does not compute them.
    #[error("{}", unknown_command_text(path, suggestions))]
    UnknownCommand {
        path: Vec<String>,
        suggestions: Vec<String>,
    },

    #[error("command `{command}` is not available via the {frontend} frontend")]
    NotAvailableForFrontend { command: String, frontend: String },

    #[error(
        "unknown flag '--{flag}' for command `{}`\n  try `awman {} --help`",
        command.join(" "),
        command.join(" ")
    )]
    UnknownFlag { command: Vec<String>, flag: String },

    #[error("missing required flag --{flag} for command `{}`", command.join(" "))]
    MissingRequiredFlag { command: Vec<String>, flag: String },

    #[error(
        "missing required argument {argument} for command `{}`",
        command.join(" ")
    )]
    MissingRequiredArgument {
        command: Vec<String>,
        argument: String,
    },

    #[error(
        "unexpected argument '{argument}' for command `{}`\n  try `awman {} --help`",
        command.join(" "),
        command.join(" ")
    )]
    UnexpectedArgument {
        command: Vec<String>,
        argument: String,
    },

    #[error(
        "flags --{a} and --{b} cannot be used together on `{}`",
        command.join(" ")
    )]
    MutuallyExclusive {
        command: Vec<String>,
        a: String,
        b: String,
    },

    #[error("{}", invalid_flag_value_text(command, flag, reason))]
    InvalidFlagValue {
        command: Vec<String>,
        flag: String,
        reason: String,
    },

    #[error(
        "invalid value for {argument} on `{}`: {reason}",
        command.join(" ")
    )]
    InvalidArgumentValue {
        command: Vec<String>,
        argument: String,
        reason: String,
    },

    // ── TUI command-box parsing ───────────────────────────────────────────
    #[error("could not parse command-box input: {0}")]
    CommandBoxParse(String),

    // ── Workflow / worktree lifecycle ─────────────────────────────────────
    #[error("command aborted by user")]
    Aborted,

    /// An interactively accepted branch/worktree name was claimed by
    /// someone else between review and exclusive creation (WI 0172). The
    /// workflow returns to the same review with the draft retained; nothing
    /// of this attempt remains except `retained`.
    #[error("{conflict} (repository {repository}); choose another name")]
    CheckoutNameConflict {
        row: crate::data::naming_review::NamingRowId,
        repository: String,
        field: crate::data::naming_review::NamingFieldKind,
        conflict: Box<crate::engine::git::NameConflict>,
        retained: Vec<String>,
    },

    /// A failed worktree merge-back that is still unresolved after the
    /// merge-fix agent ran. The merge state is left in `git_root`.
    #[error(
        "merge of branch {branch} is still unresolved in {}; resolve it there (worktree kept at {})",
        git_root.display(),
        worktree_path.display()
    )]
    MergeConflict {
        branch: String,
        worktree_path: PathBuf,
        git_root: PathBuf,
    },

    #[error(
        "merge target '{target_branch}' has uncommitted changes; commit or stash them, then merge '{branch}' from the worktree at {}",
        worktree_path.display()
    )]
    MergeTargetDirty {
        target_branch: String,
        branch: String,
        worktree_path: PathBuf,
    },

    #[error("worktree already exists at {path} (branch {branch}); pass --on-existing-worktree resume to continue in it, or --on-existing-worktree recreate to delete it and its branch and start over")]
    WorktreeExists { path: PathBuf, branch: String },

    // ── Remote command ────────────────────────────────────────────────────
    #[error(
        "remote target address is missing or invalid; define a target with `awman config set --global remote.targets.NAME.url URL`, then pass `--remote NAME` or run `awman config set --global remote.default NAME`"
    )]
    MissingRemoteAddress,

    #[error(
        "remote API key is missing; run `awman config set --global remote.targets.NAME.apiKey KEY` for the target you use"
    )]
    MissingApiKey,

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

    // ── API ───────────────────────────────────────────────────────────────
    #[error("API workdir not found: {path}")]
    ApiWorkdirNotFound { path: PathBuf },

    #[error("worker workdir root '{root}' is inside a git repository ({git_root}); list it in daemon.features.worker.push.workDirs.allow instead, or choose a directory that only contains repositories")]
    ApiWorkdirRootInvalid { root: PathBuf, git_root: PathBuf },

    // ── Daemon ────────────────────────────────────────────────────────────
    #[error("the awman daemon is not running; start it with `awman daemon start`")]
    DaemonNotRunning,

    #[error("the awman daemon is already running (PID {pid}); stop it with `awman daemon stop`")]
    DaemonAlreadyRunning { pid: u32 },

    #[error(
        "no daemon feature is enabled; enable one first, for example \
         `awman config set daemon.features.worker.enabled true`"
    )]
    DaemonNoFeatures,

    /// The daemon answered a local request with a 4xx/5xx status; `body` is
    /// the response body as returned.
    #[error("the daemon returned HTTP {status}: {body}")]
    DaemonHttpStatus { status: u16, body: String },

    // ── Session creation (multi-session frontends: API, future desktop, …) ──
    // Typed so that a frontend can map each to the right transport status
    // (e.g. HTTP 400 vs 403) without inspecting the message string. Display
    // text names the failed rule for allowlist refusals.
    #[error("session_type must be 'local' or 'remote'; got '{got}'")]
    SessionInvalidType { got: String },

    #[error("workdir is required when session_type is 'local'")]
    SessionWorkdirRequired,

    #[error("Cannot resolve path: {path}")]
    SessionWorkdirUnresolvable { path: String },

    #[error("Workdir '{requested}' is not allowed: {rule}")]
    SessionWorkdirNotAllowed {
        requested: String,
        rule: crate::command::session_create::WorkdirRefusal,
        allowed: Vec<String>,
        roots: Vec<String>,
    },

    #[error("repo_url is required when session_type is 'remote'")]
    SessionRepoUrlRequired,

    #[error("repo_url must be non-empty")]
    SessionRepoUrlEmpty,

    #[error("repo_url must use http(s), ssh, or git scheme")]
    SessionRepoUrlInvalidScheme { url: String },

    /// `base_ref`, `merge_refs` or `push` given on a local session (WI 0133).
    #[error("{field} is only valid when session_type is 'remote'")]
    SessionFieldRemoteOnly { field: &'static str },

    /// `base_ref`, `merge_refs` or `push` given on a remote session without
    /// `branch`: they all act on the session branch (WI 0133).
    #[error("{field} requires branch on a remote session")]
    SessionFieldRequiresBranch { field: &'static str },

    /// A `branch`, `base_ref` or `merge_refs` entry that is not an acceptable
    /// ref spelling (WI 0133).
    #[error("{field} '{value}' is not a valid git ref name: {reason}")]
    SessionRefInvalid {
        field: &'static str,
        value: String,
        reason: String,
    },

    /// An `agents` list that names nothing, a malformed name or one name twice.
    #[error("agents is not valid: {reason}")]
    SessionAgentsInvalid { reason: String },

    /// An `agents` entry without a definition. Its own code, because
    /// `unknown_agent` answers 404 and this is part of the request.
    #[error("{message}")]
    SessionAgentUnknown { message: String },

    // ── Session Git credentials and command secrets (WI 0145) ─────────────
    /// `git_auth` on a session whose repository the session helper cannot
    /// serve: not a remote session, or not `https://` (or `http://` to a
    /// loopback host).
    #[error("git_auth is not supported for this session: {reason}")]
    GitAuthUnsupportedUrl { reason: String },

    /// `git_auth` on a platform without the session credential socket.
    #[error("git_auth is not supported on this platform")]
    GitAuthUnsupportedPlatform,

    /// A malformed `git_auth` value. The reason never contains the secret.
    #[error("invalid git_auth: {reason}")]
    GitAuthInvalid { reason: String },

    /// An authenticated Git operation at admission (the merge-ref
    /// advertisement) was refused for its credentials.
    #[error("{message}")]
    GitAuthFailed { message: String },

    /// A snapshot request that can't be right, whatever is stored.
    #[error("invalid snapshot request: {reason}")]
    SnapshotInvalid { reason: String },

    /// A snapshot ID of a method that this awman doesn't have.
    #[error("snapshot method '{method}' is not available in this awman")]
    SnapshotMethodUnavailable { method: String },

    #[error("workspace snapshot '{id}' was not found")]
    SnapshotNotFound { id: String },

    /// Nothing was taken. `path` is one example of what would be missing.
    #[error("the snapshot would leave out files at {path}, because {reason}")]
    SnapshotIncomplete {
        path: String,
        reason: crate::data::workspace_snapshot::SnapshotGap,
    },

    #[error("the repository has no commit yet, so no snapshot can be taken")]
    SnapshotEmptyRepository,

    #[error("the workspace changed while the snapshot was taken ({path}); try again")]
    SnapshotWorkspaceChanged { path: String },

    #[error("snapshots are only for this computer's owner, over the local listener")]
    SnapshotsOwnerOnly,

    #[error("the session was created without snapshots")]
    SnapshotsNotEnabled,

    #[error("a container of an earlier command in this session may still be running; awman keeps trying to remove it")]
    SessionCleanupPending,

    #[error("the session belongs to an owner with a lease; send its current epoch")]
    LeaseRequired,

    #[error("this epoch does not own the session now; take the session over with a higher one")]
    LeaseLost,

    #[error("a session's lease is only for this computer's owner, over the local listener")]
    LeaseOwnerOnly,

    /// The caller's epoch is lower than one that the session has seen.
    #[error("lease_epoch {epoch} is lower than one that this session has seen")]
    SnapshotLeaseLost { epoch: u64 },

    /// `stored` or `keep` names a snapshot that no other machine has yet.
    #[error("snapshot '{id}' is not stored (yet), so older ones must stay")]
    SnapshotPending { id: String },

    #[error("too many snapshot releases are running; try again later")]
    SnapshotReleaseBusy,

    /// The remote couldn't be reached or refused a snapshot operation.
    #[error("{message}")]
    SnapshotRemoteFailed { code: &'static str, message: String },

    /// The session was created with `git_auth`, but the daemon restarted and
    /// no longer holds that in-memory credential.
    #[error(
        "the daemon restarted and this session's Git credentials were lost; open a new session"
    )]
    CredentialsLost,

    /// A queued command had `secrets`, but the daemon restarted before it
    /// ran and no longer holds their in-memory values.
    #[error("the daemon restarted and this command's secrets were lost; submit it again")]
    CommandSecretsLost,

    // ── Remote ────────────────────────────────────────────────────────────
    #[error("no remote session id; pass --session <id> or run `awman remote session start` first")]
    RemoteSessionMissing,

    #[error("failed to kill remote session '{session_id}': {reason}")]
    RemoteSessionKillFailed { session_id: String, reason: String },

    // ── Work item / spec ──────────────────────────────────────────────────────
    /// Resolving, staging or creating a work item (WI 0147).
    #[error(transparent)]
    WorkItem(crate::command::work_item::WorkItemError),

    /// Live draft sync or its final upload failed; the draft is kept.
    #[error(transparent)]
    DraftSync(crate::command::work_item::draft_sync::DraftSyncError),

    #[error("work item {number} not found in aspec/work-items/")]
    WorkItemNotFound { number: u32 },

    #[error("spec template missing at {path}; create this file or set workItems.template to an existing template inside the primary repository or project folder")]
    SpecTemplateMissing { path: std::path::PathBuf },

    #[error("invalid overlay spec '{spec}': {reason}")]
    InvalidOverlaySpec { spec: String, reason: String },

    #[error("unknown config field '{name}'; similar fields: {suggestions}")]
    UnknownConfigField { name: String, suggestions: String },

    #[error("stdin is not a TTY; provide --{prompt} on the command line")]
    InteractiveInputUnavailable { prompt: String },

    #[error("no preset answer for {question}")]
    PresetAnswerMissing { question: String },

    #[error("workflow file not found: {path}")]
    WorkflowFileNotFound { path: std::path::PathBuf },

    #[error("workflow name is ambiguous; matching files:\n{choices}\nChoose a file in workflow prerequisite review, or pass its absolute path (./ selects the invoking directory).")]
    AmbiguousWorkflowFile { choices: String },

    // ── Workflow prerequisites (WI 0149) ──────────────────────────────────
    /// A prerequisite is still unsatisfied after prompts and policy, and the
    /// `unresolved` policy is `fail`. Raised before any container starts.
    #[error(
        "workflow prerequisites unresolved\n{}\n\nGrant them with the --prerequisite-identity, --prerequisite-ssh or --prerequisite-token options of `awman exec workflow`, or rerun it with `--prerequisite-unresolved warn` to continue anyway.",
        report.render_lines().join("\n")
    )]
    WorkflowPrerequisitesUnresolved {
        report: Box<crate::data::workflow_prerequisites::WorkflowPrerequisiteReport>,
    },

    /// An API or squad-daemon client passed a `--prerequisite-*` flag that
    /// grants more than the server's global policy allows.
    #[error("flag '{flag}' would grant beyond the server's global prerequisite policy; set workflows.prerequisites.allowApiClientGrants in the server's global config")]
    PrerequisiteWideningRefused { flag: String },

    /// A `--prerequisite-*` value this build cannot honour yet.
    #[error("flag '{flag}' is unsupported until per-command secrets are available")]
    PrerequisiteFlagUnsupported { flag: String },

    // ── Read-only workspace (WI 0152) ─────────────────────────────────────
    /// `--read-only-workspace` (or a workflow step's `read_only_workspace`)
    /// on a runtime that cannot mount the workspace read-only. Raised before
    /// any side effect; the run is never downgraded to a writable workspace.
    #[error("the {runtime} runtime cannot mount the workspace read-only; --read-only-workspace is refused rather than run with a writable workspace")]
    ReadOnlyWorkspaceUnsupported { runtime: String },

    // ── Declared, not yet available (WI 0070) ─────────────────────────────
    /// A flag or command the catalogue declares whose behavior is not wired
    /// in this build. Refused as invalid usage before any side effect; it is
    /// never silently accepted. `option` is the flag's long name, or `None`
    /// when the command itself is pending. See
    /// `dispatch::catalogue::PENDING_OPTIONS`.
    #[error("{}", option_pending_message(command, option.as_deref()))]
    OptionPending {
        command: Vec<String>,
        option: Option<String>,
    },

    // ── Agents (`awman agents …`) ─────────────────────────────────────────
    #[error("no agent matches {reference:?}; run `awman agents ls` to see running agents")]
    AgentNotFound { reference: String },

    #[error("agent {reference:?} is no longer running")]
    AgentNoLongerRunning { reference: String },

    #[error("agent {reference:?} is stopped, not running; `awman clean` removes stopped agents")]
    AgentNotRunning { reference: String },

    #[error(
        "agent {reference:?} was replaced by a newer one with the same name; re-run `awman agents ls`"
    )]
    AgentReplaced { reference: String },

    #[error("agent reference {reference:?} is ambiguous; matches: {}", candidates.join(", "))]
    AgentAmbiguous {
        reference: String,
        candidates: Vec<String>,
    },

    #[error("an agent id, id prefix or name is required")]
    AgentReferenceEmpty,

    #[error(
        "cannot attach to {name}: its launching awman process has exited; {runtime} can only attach while that process is running"
    )]
    AgentOwnerGone { name: String, runtime: String },

    // ── Catch-all ─────────────────────────────────────────────────────────
    #[error("not yet implemented: {0}")]
    NotImplemented(&'static str),

    #[error("{0}")]
    Other(String),
}

/// The user-facing text of [`CommandError::OptionPending`].
fn option_pending_message(command: &[String], option: Option<&str>) -> String {
    let command = command.join(" ");
    match option {
        Some(option) => format!(
            "--{option} is not available yet on `{command}` in this build; it is refused \
             rather than ignored"
        ),
        None => format!("`{command}` is not available yet in this build"),
    }
}

/// An unknown command, its nearest catalogue match when there is one, and
/// where the full command list is.
fn unknown_command_text(path: &[String], suggestions: &[String]) -> String {
    let mut text = format!("unknown command: {}", path.join(" "));
    if let Some(nearest) = suggestions.first() {
        text.push_str(&format!("\n  did you mean `awman {nearest}`?"));
    }
    text
}

/// An invalid flag value. A replaced flag's reason is already the whole
/// message (`--issue was replaced by --work-item; use …`).
fn invalid_flag_value_text(command: &[String], flag: &str, reason: &str) -> String {
    if crate::command::dispatch::catalogue::CommandCatalogue::get()
        .replaced_flag(flag)
        .is_some()
    {
        reason.to_string()
    } else if command.is_empty() {
        format!("invalid value for --{flag}: {reason}")
    } else {
        format!(
            "invalid value for --{flag} on `{}`: {reason}",
            command.join(" ")
        )
    }
}

impl CommandError {
    /// The refusal for a declared-but-unwired flag (`option`) or command.
    pub fn option_pending(command: &[&str], option: Option<&str>) -> Self {
        CommandError::OptionPending {
            command: command.iter().map(|part| (*part).to_string()).collect(),
            option: option.map(str::to_string),
        }
    }

    /// A copy of an error `parse_raw_args` can produce, so a parse result held
    /// behind a shared handle can report it from every accessor. `None` for
    /// any other variant, most of which wrap uncloneable engine or data errors.
    pub fn clone_parse_stage(&self) -> Option<CommandError> {
        Some(match self {
            CommandError::UnknownCommand { path, suggestions } => CommandError::UnknownCommand {
                path: path.clone(),
                suggestions: suggestions.clone(),
            },
            CommandError::UnknownFlag { command, flag } => CommandError::UnknownFlag {
                command: command.clone(),
                flag: flag.clone(),
            },
            CommandError::InvalidFlagValue {
                command,
                flag,
                reason,
            } => CommandError::InvalidFlagValue {
                command: command.clone(),
                flag: flag.clone(),
                reason: reason.clone(),
            },
            CommandError::InvalidArgumentValue {
                command,
                argument,
                reason,
            } => CommandError::InvalidArgumentValue {
                command: command.clone(),
                argument: argument.clone(),
                reason: reason.clone(),
            },
            CommandError::UnexpectedArgument { command, argument } => {
                CommandError::UnexpectedArgument {
                    command: command.clone(),
                    argument: argument.clone(),
                }
            }
            CommandError::OptionPending { command, option } => CommandError::OptionPending {
                command: command.clone(),
                option: option.clone(),
            },
            _ => return None,
        })
    }

    /// An unknown command, with the catalogue's near misses attached.
    pub fn unknown_command(path: &[&str]) -> Self {
        CommandError::UnknownCommand {
            path: path.iter().map(|s| s.to_string()).collect(),
            suggestions: crate::command::dispatch::catalogue::CommandCatalogue::get().suggest(path),
        }
    }

    pub fn missing_required_flag(command: &[&str], flag: impl Into<String>) -> Self {
        CommandError::MissingRequiredFlag {
            command: command.iter().map(|s| s.to_string()).collect(),
            flag: flag.into(),
        }
    }

    pub fn missing_required_argument(command: &[&str], argument: impl Into<String>) -> Self {
        CommandError::MissingRequiredArgument {
            command: command.iter().map(|s| s.to_string()).collect(),
            argument: argument.into(),
        }
    }

    pub fn unknown_flag(command: &[&str], flag: impl Into<String>) -> Self {
        CommandError::UnknownFlag {
            command: command.iter().map(|s| s.to_string()).collect(),
            flag: flag.into(),
        }
    }

    pub fn unexpected_argument(command: &[&str], argument: impl Into<String>) -> Self {
        CommandError::UnexpectedArgument {
            command: command.iter().map(|s| s.to_string()).collect(),
            argument: argument.into(),
        }
    }

    pub fn mutually_exclusive(
        command: &[&str],
        a: impl Into<String>,
        b: impl Into<String>,
    ) -> Self {
        CommandError::MutuallyExclusive {
            command: command.iter().map(|s| s.to_string()).collect(),
            a: a.into(),
            b: b.into(),
        }
    }
}

/// `EngineError` bubbles up as `CommandError::Engine` — except for the five
/// remote-transport variants, which have Layer 2 twins this maps onto. The
/// HTTP client moved to Layer 1 in WI 0114 F-28; Layer 2 code (the squad
/// gateway, `remote.rs`) still raises and matches its own `Remote*` variants,
/// and every CLI message and exit code stayed as it was.
impl From<crate::engine::daemon::AcquireError> for CommandError {
    fn from(error: crate::engine::daemon::AcquireError) -> Self {
        match error {
            crate::engine::daemon::AcquireError::AlreadyRunning { pid } => {
                Self::DaemonAlreadyRunning { pid }
            }
            other => other.into_engine_error().into(),
        }
    }
}

impl From<EngineError> for CommandError {
    fn from(err: EngineError) -> Self {
        match err {
            EngineError::Data(e @ DataError::Project(_))
            | EngineError::Data(e @ DataError::RevisionConflict { .. })
            | EngineError::Data(e @ DataError::IncompatibleRepoPolicy { .. }) => e.into(),
            EngineError::RemoteTimeout => CommandError::RemoteTimeout,
            EngineError::RemoteConnectionRefused(reason) => {
                CommandError::RemoteConnectionRefused(reason)
            }
            EngineError::RemoteHttpStatus { status, body } => {
                CommandError::RemoteHttpStatus { status, body }
            }
            EngineError::ProjectPlanMissing => CommandError::ProjectPlanMissing,
            EngineError::ProjectPromptUndeliverable { agent, reason } => {
                CommandError::ProjectPromptUndeliverable { agent, reason }
            }
            EngineError::ProjectAgentDirsUnsupported { agent } => {
                CommandError::ProjectAgentDirsUnsupported { agent }
            }
            EngineError::SnapshotIncomplete { path, reason } => {
                CommandError::SnapshotIncomplete { path, reason }
            }
            EngineError::SnapshotEmptyRepository => CommandError::SnapshotEmptyRepository,
            EngineError::SnapshotWorkspaceChanged { path } => {
                CommandError::SnapshotWorkspaceChanged { path }
            }
            EngineError::MalformedSseEvent(msg) => CommandError::MalformedSseEvent(msg),
            EngineError::RemoteTransport(msg) => CommandError::RemoteTransport(msg),
            // A command error that crossed the engine comes back unchanged.
            EngineError::Caller(e) => match e.downcast::<CommandError>() {
                Ok(e) => *e,
                Err(e) => CommandError::Engine(EngineError::Caller(e)),
            },
            other => CommandError::Engine(other),
        }
    }
}

/// A command error met inside the engine (the workflow step factory, a
/// launch audit, a setup hook), which speaks [`EngineError`]: an engine
/// error keeps its type, and any other command error crosses as
/// [`EngineError::Caller`] and comes back unchanged through
/// `From<EngineError> for CommandError`.
impl From<CommandError> for EngineError {
    fn from(err: CommandError) -> Self {
        match err {
            CommandError::Engine(e) => e,
            other => EngineError::Caller(Box::new(other)),
        }
    }
}

/// `DataError` bubbles up as `CommandError::Data` — except for the overlay
/// grammar's rejection, which has a Layer 2 twin so that a malformed
/// `overlays:` entry keeps the invalid-usage exit code and the message the
/// CLI has always printed for it. The grammar moved to Layer 0 in WI 0114
/// F-27; this mapping is what kept that move behaviour-preserving.
impl From<DataError> for CommandError {
    fn from(err: DataError) -> Self {
        match err {
            e @ DataError::IncompatibleRepoPolicy { .. } => {
                CommandError::Project(ProjectOpErrorData {
                    code: ProjectErrorCode::IncompatibleRepoPolicy,
                    message: e.to_string(),
                })
            }
            DataError::Project(crate::data::project::ProjectStoreError::RevisionConflict {
                ..
            }) => CommandError::ProjectRevisionConflict {
                name: "selected project".into(),
            },
            DataError::Project(e) => CommandError::Project(ProjectOpErrorData {
                code: e.code(),
                message: e.to_string(),
            }),
            DataError::RevisionConflict { .. } => CommandError::ProjectRevisionConflict {
                name: "selected project".into(),
            },
            DataError::InvalidOverlaySpec { spec, reason } => {
                CommandError::InvalidOverlaySpec { spec, reason }
            }
            other => CommandError::Data(other),
        }
    }
}

impl CommandError {
    /// Structured detail for machine-readable failures, when a variant has
    /// it: the `details` object of a `--json` error, an API failure and a
    /// relayed result. `None` for every other failure.
    pub fn details(&self) -> Option<serde_json::Value> {
        match self {
            Self::HostSettingsBudget(failure) => failure.details(),
            Self::WorkflowRepairExhausted { error, .. }
            | Self::LeaderConfigured { error, .. }
            | Self::SquadImagePreparationFailed { error, .. } => error.details(),
            Self::Relayed(error) => error.details.clone(),
            Self::SnapshotMethodUnavailable { method } => {
                Some(serde_json::json!({ "method": method }))
            }
            Self::SnapshotIncomplete { path, reason } => {
                Some(serde_json::json!({ "path": path, "reason": reason }))
            }
            Self::Startup { source, .. } => source.details(),
            Self::Engine(EngineError::Caller(inner)) => inner
                .downcast_ref::<CommandError>()
                .and_then(CommandError::details),
            _ => None,
        }
    }

    /// Shared process and API completion classification.
    pub fn exit_code(&self) -> u8 {
        match self {
            Self::Relayed(error) => u8::try_from(error.exit_code).unwrap_or(1),
            Self::Startup { source, .. } => source.exit_code(),
            Self::QueueCheckout(_) | Self::QueuePick(_) | Self::CapacitySavedNotApplied { .. } => 1,
            CommandError::ProjectNotFound { .. }
            | CommandError::ProjectUnavailable { .. }
            | CommandError::ProjectNeedsApproval { .. }
            | CommandError::ProjectRevisionConflict { .. }
            | CommandError::ProjectBindingUnauthorized { .. }
            | CommandError::ProjectBindingUnavailable { .. }
            | CommandError::ProjectSetupMissing { .. }
            | CommandError::ProjectSetupNotProjectOwned
            | CommandError::ProjectRuntimeUnsupported { .. }
            | CommandError::ProjectPromptUndeliverable { .. }
            | CommandError::ProjectAgentDirsUnsupported { .. }
            | CommandError::ProjectPlanMissing
            | CommandError::ProjectContextScope
            | CommandError::ProjectObserverForbidden
            | CommandError::ProjectRemoteMissing { .. }
            | CommandError::ProjectLeaseUnsupported
            | CommandError::ProjectInUse { .. }
            | CommandError::ProjectWorktreePlainDirectory { .. }
            | CommandError::Project(_) => 2,
        CommandError::Aborted => 130,
        CommandError::CheckoutNameConflict { .. } => 1,
        CommandError::Edit(_) => 1,
        CommandError::WorkItem(e) => e.exit_code(),
        CommandError::DraftSync(_) => 1,
        CommandError::DaemonHttpStatus { status: 404, .. } => 4,

        // Exit 2 — invalid usage / parse / flag conflict
        CommandError::ProcessScopedSetting { .. }
        | CommandError::UnknownCommand { .. }
        | CommandError::UnknownFlag { .. }
        | CommandError::MissingRequiredFlag { .. }
        | CommandError::MissingRequiredArgument { .. }
        | CommandError::UnexpectedArgument { .. }
        | CommandError::MutuallyExclusive { .. }
        | CommandError::InvalidFlagValue { .. }
        | CommandError::InvalidArgumentValue { .. }
        | CommandError::CommandBoxParse(_)
        | CommandError::InvalidOverlaySpec { .. }
        | CommandError::UnknownConfigField { .. }
        | CommandError::InteractiveInputUnavailable { .. }
        | CommandError::PresetAnswerMissing { .. }
        | CommandError::AmbiguousWorkflowFile { .. }
        | CommandError::WorkflowPrerequisitesUnresolved { .. }
        | CommandError::PrerequisiteWideningRefused { .. }
        | CommandError::PrerequisiteFlagUnsupported { .. }
        | CommandError::ReadOnlyWorkspaceUnsupported { .. }
        | CommandError::OptionPending { .. }
        // Session-creation validation failures are invalid-usage class.
        | CommandError::SessionInvalidType { .. }
        | CommandError::SessionWorkdirRequired
        | CommandError::SessionWorkdirUnresolvable { .. }
        | CommandError::SessionWorkdirNotAllowed { .. }
        | CommandError::ApiWorkdirRootInvalid { .. }
        | CommandError::SessionRepoUrlRequired
        | CommandError::SessionRepoUrlEmpty
        | CommandError::SessionRepoUrlInvalidScheme { .. }
        | CommandError::SessionFieldRemoteOnly { .. }
        | CommandError::SessionFieldRequiresBranch { .. }
        | CommandError::SessionRefInvalid { .. }
        | CommandError::SessionAgentsInvalid { .. }
        | CommandError::SessionAgentUnknown { .. }
        | CommandError::GitAuthUnsupportedUrl { .. }
        | CommandError::GitAuthUnsupportedPlatform
        | CommandError::GitAuthInvalid { .. }
        | CommandError::SnapshotInvalid { .. }
        | CommandError::AgentAmbiguous { .. }
        | CommandError::AgentReferenceEmpty => 2,

        // Exit 4 — missing referenced resource
        CommandError::WorkItemNotFound { .. }
        | CommandError::SpecTemplateMissing { .. }
        | CommandError::WorkflowFileNotFound { .. }
        | CommandError::ApiWorkdirNotFound { .. }
        | CommandError::AgentNotFound { .. }
        | CommandError::AgentNoLongerRunning { .. }
        | CommandError::AgentNotRunning { .. }
        | CommandError::AgentReplaced { .. } => 4,

        // Engine failures carry their own class (3 only for a missing or
        // failing Docker/Apple Containers backend, 1 otherwise).
        CommandError::Engine(e) => e.exit_code(),
        CommandError::Data(e) => e.exit_code(),
        CommandError::RuntimeWaitFailed(_) => 1,
        CommandError::WorktreeGitMountUnsupported { .. } => 2,
        CommandError::ProfileOutputIncomplete => 1,
        CommandError::NativeCapabilityUnavailable(_) => 1,
        CommandError::InvalidRequest(_) => 2,
        CommandError::HostSettingsBudget(_) => 2,
        // A known nonzero provider exit is reported through the outcome; a
        // failed automation result is a runtime failure.
        CommandError::AutomationFailed { .. } => 1,
        CommandError::MergeConflict { .. } => 1,
        CommandError::MergeTargetDirty { .. } | CommandError::WorktreeExists { .. } => 1,
        CommandError::MissingRemoteAddress
        | CommandError::MissingApiKey
        | CommandError::RemoteTimeout
        | CommandError::RemoteConnectionRefused(_)
        | CommandError::RemoteHttpStatus { .. }
        | CommandError::MalformedSseEvent(_)
        | CommandError::RemoteTransport(_) => 1,
        CommandError::DaemonNotRunning
        | CommandError::DaemonAlreadyRunning { .. }
        | CommandError::DaemonNoFeatures
        | CommandError::DaemonHttpStatus { .. }
        | CommandError::RemoteSessionMissing
        | CommandError::RemoteSessionKillFailed { .. } => 1,
        CommandError::NotImplemented(_) => 1,
        CommandError::NotAvailableForFrontend { .. } => 1,
        CommandError::AgentOwnerGone { .. } => 1,
        CommandError::GitAuthFailed { .. }
        | CommandError::SnapshotMethodUnavailable { .. }
        | CommandError::SnapshotNotFound { .. }
        | CommandError::SnapshotIncomplete { .. }
        | CommandError::SnapshotEmptyRepository
        | CommandError::SnapshotWorkspaceChanged { .. }
        | CommandError::SnapshotsOwnerOnly
        | CommandError::LeaseRequired
        | CommandError::LeaseLost
        | CommandError::LeaseOwnerOnly
        | CommandError::SnapshotsNotEnabled
        | CommandError::SessionCleanupPending
        | CommandError::SnapshotLeaseLost { .. }
        | CommandError::SnapshotPending { .. }
        | CommandError::SnapshotReleaseBusy
        | CommandError::SnapshotRemoteFailed { .. }
        | CommandError::CredentialsLost
        | CommandError::CommandSecretsLost => 1,
        CommandError::SettingsProfileBusy(_) | CommandError::NativeSessionNotFound | CommandError::CredentialsChanged { .. } | CommandError::ProfileOwnerRequired => 1,
        CommandError::WorkflowRepoScope { .. } => 2,
        CommandError::LeaseWorkflowRefused { .. }
        | CommandError::WorkflowAcpFallbackRefused { .. }
        | CommandError::WorkflowAcpUnsupported { .. }
        | CommandError::AgentDockerfilesMissing { .. }
        | CommandError::AgentPoolKeysCollide { .. }
        | CommandError::AgentPoolDockerfilesMissing { .. }
        | CommandError::DefaultLeaderInvalid { .. }
        | CommandError::SquadLeaderMissing { .. }
        | CommandError::SquadTaskAgentInvalid { .. }
        | CommandError::SquadTaskContextMismatch { .. }
        | CommandError::SquadLegacyRecipesRefused { .. }
        | CommandError::SquadAgentImageNotPrepared { .. }
        | CommandError::SquadProjectWorkflowUnsupported { .. } => 1,
        CommandError::DynamicLeaderAborted
        | CommandError::DynamicLeaderFailed { .. }
        | CommandError::DynamicLeaderExited { .. }
        | CommandError::LeaderVerdictInvalid { .. }
        | CommandError::LeaderProceedRefused { .. } => 1,
        CommandError::WorkflowRepairExhausted { error, .. }
        | CommandError::LeaderConfigured { error, .. }
        | CommandError::SquadImagePreparationFailed { error, .. } => error.exit_code(),
        CommandError::ProjectAgentImageUnavailable { .. } => 1,
        CommandError::AgentDefinitionDeclined { .. } => 1,
        CommandError::AuthoringWorkspaceReadOnly { .. } | CommandError::SeedExists { .. } => 2,
        CommandError::RepoTree(_) => 1,
        CommandError::Other(_) => 1,
    }
    }

    /// The HTTP status class the API reports for this failure (as
    /// `error_status` in a command's result, and on session creation).
    ///
    /// Agent-definition failures carry their own class: an agent nobody
    /// defined is "not found" (404), and a definition that has not been
    /// approved is "forbidden" (403) — the API never approves one. Everything
    /// else follows the exit-code class: invalid usage is 400, a missing
    /// resource 404, anything else 500. A project failure's status is its
    /// code's ([`ProjectErrorCode::http_status`]).
    ///
    /// [`ProjectErrorCode::http_status`]: crate::data::project::ProjectErrorCode::http_status
    pub fn http_status(&self) -> u16 {
        // Local and relayed failures share this one code-to-status rule.
        if let Some(code) = self.project_code().or_else(|| {
            serde_json::from_value::<ProjectErrorCode>(serde_json::Value::String(
                self.code().into(),
            ))
            .ok()
        }) {
            return code.http_status();
        }
        match self.code() {
            "aw_manifest_untrusted"
            | "agent_untrusted"
            | "forbidden"
            | "forbidden_workdir"
            | "prerequisite_widening_refused" => 403,
            "unknown_agent"
            | "native_session_not_found"
            | "not_found"
            | "snapshot_not_found"
            | "api_workdir_not_found"
            | "agent_not_found"
            | "agent_no_longer_running"
            | "agent_not_running"
            | "agent_replaced"
            | "work_item_not_found"
            | "spec_template_missing"
            | "workflow_file_not_found" => 404,
            "aw_setup_missing"
            | "aw_manifest_not_found"
            | "aw_manifest_changed"
            | "aw_manifest_uninspectable"
            | "aw_manifest_unpinned_component"
            | "workflow_acp_unsupported"
            | "settings_profile_busy"
            | "credentials_changed"
            | "process_scoped_setting"
            | "native_capability_unavailable"
            | "agent_projects_disabled"
            | "workflow_prerequisites_unresolved"
            | "antigravity_setup_required"
            | "credentials_lost"
            | "snapshot_method_unavailable"
            | "snapshot_incomplete"
            | "snapshot_empty_repository"
            | "snapshot_workspace_changed"
            | "snapshots_not_enabled"
            | "snapshot_pending"
            | "session_cleanup_pending"
            | "merge_target_dirty"
            | "merge_conflict"
            | "worktree_exists"
            | "capacity_saved_not_applied"
            | "conflict"
            | "taken"
            | "ineligible"
            | crate::data::host_settings_report::HOST_SETTINGS_BUDGET_EXCEEDED => 409,
            "git_auth_failed" => 422,
            "invalid_request"
            | "unknown_subcommand"
            | "unknown_flag"
            | "missing_required_flag"
            | "missing_required_argument"
            | "unexpected_argument"
            | "mutually_exclusive_flags"
            | "invalid_flag_value"
            | "invalid_argument_value"
            | "command_box_parse_failed"
            | "invalid_overlay_spec"
            | "unknown_config_field"
            | "interactive_input_unavailable"
            | "workflow_file_ambiguous"
            | "prerequisite_flag_unsupported"
            | "read_only_workspace_unsupported"
            | "session_invalid_type"
            | "session_workdir_required"
            | "session_workdir_unresolvable"
            | "api_workdir_root_invalid"
            | "session_repo_url_required"
            | "session_repo_url_empty"
            | "session_repo_url_invalid_scheme"
            | "session_field_remote_only"
            | "session_field_requires_branch"
            | "session_ref_invalid"
            | "session_agents_invalid"
            | "session_agent_unknown"
            | "git_auth_unsupported_url"
            | "git_auth_unsupported_platform"
            | "invalid_git_auth"
            | "snapshot_invalid"
            | "agent_ambiguous"
            | "agent_reference_empty"
            | "workflow_repo_scope"
            | "worktree_git_mount_unsupported"
            | "agent_mode_conflict"
            | "agent_mode_unsupported"
            | "invalid_secrets" => 400,
            _ => match self {
                Self::Startup { source, .. } => source.http_status(),
                Self::WorkflowRepairExhausted { error, .. }
                | Self::LeaderConfigured { error, .. }
                | Self::SquadImagePreparationFailed { error, .. } => error.http_status(),
                // An unfamiliar remote code remains intact, but never claims a
                // caller-error HTTP status just because its exit value is 2/4.
                Self::Relayed(_) => 500,
                Self::SnapshotReleaseBusy
                | Self::SnapshotLeaseLost { .. }
                | Self::LeaseRequired
                | Self::LeaseLost => 409,
                Self::SnapshotRemoteFailed { .. } => 502,
                _ => match self.exit_code() {
                    2 => 400,
                    4 => 404,
                    _ => 500,
                },
            },
        }
    }
}

/// Failure codes shared by command results and HTTP admission errors.
pub mod failure_codes {
    pub const INVALID_REQUEST: &str = "invalid_request";
    pub const UNKNOWN_FLAG: &str = "unknown_flag";
    pub const UNKNOWN_SUBCOMMAND: &str = "unknown_subcommand";
    pub const FORBIDDEN_WORKDIR: &str = "forbidden_workdir";
    pub const WORKTREE_EXISTS: &str = "worktree_exists";
    pub const MERGE_CONFLICT: &str = "merge_conflict";
    pub const MERGE_TARGET_DIRTY: &str = "merge_target_dirty";
    pub const WORKFLOW_PREREQUISITES_UNRESOLVED: &str = "workflow_prerequisites_unresolved";
    pub const UNKNOWN_AGENT: &str = "unknown_agent";
    pub const AGENT_UNTRUSTED: &str = "agent_untrusted";
}

/// The post-admission stages a queued command can fail in, as the API
/// reports them in `result.failure.stage` (WI 0137 §1). Engine outcomes and
/// post-command stages the queue worker names itself (`step`, `teardown`,
/// `push`, `setup`) use the same spellings.
pub mod failure_stages {
    /// `/v1/worker/runs` session setup, before the command ran.
    pub const SETUP: &str = "setup";
    /// After admission, before any container started: argument resolution,
    /// agent lookup, an existing worktree, a missing resource.
    pub const PREFLIGHT: &str = "preflight";
    /// An unresolved workflow prerequisite (WI 0149).
    pub const WORKFLOW_PREREQUISITES: &str = "workflow_prerequisites";
    /// While the command's own work ran: the `exec prompt` agent, or a
    /// main-phase workflow step.
    pub const STEP: &str = "step";
    /// A workflow teardown step.
    pub const TEARDOWN: &str = "teardown";
    /// Worktree merge-back.
    pub const MERGE: &str = "merge";
    /// Remote-session push-back.
    pub const PUSH: &str = "push";
}

impl CommandError {
    /// The pipeline stage a failure belongs to, reported by the API as
    /// `result.failure.stage` (WI 0137 §1). The legacy `result.stage` keeps
    /// its pre-0137 meaning and is only filled for an unresolved prerequisite.
    ///
    /// Every variant names a stage: usage, lookup and configuration failures
    /// happen before any container starts (`preflight`); merge-back failures
    /// are `merge`; an unresolved prerequisite is `workflow_prerequisites`;
    /// anything raised while the command's work was running — engine and
    /// data failures, an abort, the catch-alls — is `step`. The match is
    /// exhaustive on purpose: a new variant must pick its stage here.
    pub fn stage(&self) -> &'static str {
        use failure_stages::*;
        match self {
            Self::Startup { source, .. } => source.stage(),
            Self::Relayed(_) => STEP,
            Self::QueueCheckout(_) | Self::QueuePick(_) | Self::CapacitySavedNotApplied { .. } => {
                PREFLIGHT
            }
            CommandError::ProjectNotFound { .. }
            | CommandError::ProjectUnavailable { .. }
            | CommandError::ProjectNeedsApproval { .. }
            | CommandError::ProjectRevisionConflict { .. }
            | CommandError::ProjectBindingUnauthorized { .. }
            | CommandError::ProjectBindingUnavailable { .. }
            | CommandError::ProjectSetupMissing { .. }
            | CommandError::ProjectSetupNotProjectOwned
            | CommandError::ProjectRuntimeUnsupported { .. }
            | CommandError::ProjectPromptUndeliverable { .. }
            | CommandError::ProjectAgentDirsUnsupported { .. }
            | CommandError::ProjectPlanMissing
            | CommandError::ProjectContextScope
            | CommandError::ProjectObserverForbidden
            | CommandError::ProjectRemoteMissing { .. }
            | CommandError::ProjectLeaseUnsupported
            | CommandError::ProjectInUse { .. }
            | CommandError::ProjectWorktreePlainDirectory { .. }
            | CommandError::Project(_) => PREFLIGHT,
            CommandError::WorkflowPrerequisitesUnresolved { .. } => WORKFLOW_PREREQUISITES,

            CommandError::GitAuthFailed { .. } | CommandError::CredentialsLost => {
                crate::data::fs::api_db::failure_stages::GIT_AUTH
            }
            CommandError::SnapshotRemoteFailed { .. } => {
                crate::data::fs::api_db::failure_stages::PUSH
            }
            CommandError::SettingsProfileBusy(_)
            | CommandError::NativeSessionNotFound
            | CommandError::CredentialsChanged { .. }
            | CommandError::ProfileOwnerRequired => PREFLIGHT,
            CommandError::WorkflowRepoScope { .. }
            | CommandError::LeaseWorkflowRefused { .. }
            | CommandError::WorkflowAcpFallbackRefused { .. }
            | CommandError::WorkflowAcpUnsupported { .. }
            | CommandError::AgentDockerfilesMissing { .. }
            | CommandError::AgentPoolKeysCollide { .. }
            | CommandError::AgentPoolDockerfilesMissing { .. }
            | CommandError::DefaultLeaderInvalid { .. }
            | CommandError::SquadLeaderMissing { .. }
            | CommandError::SquadTaskAgentInvalid { .. }
            | CommandError::SquadTaskContextMismatch { .. }
            | CommandError::SquadLegacyRecipesRefused { .. }
            | CommandError::SquadAgentImageNotPrepared { .. }
            | CommandError::SquadProjectWorkflowUnsupported { .. } => PREFLIGHT,
            // The leader ran: its failures belong to the command's work.
            CommandError::DynamicLeaderAborted
            | CommandError::DynamicLeaderFailed { .. }
            | CommandError::DynamicLeaderExited { .. }
            | CommandError::LeaderVerdictInvalid { .. }
            | CommandError::LeaderProceedRefused { .. } => STEP,
            CommandError::WorkflowRepairExhausted { error, .. }
            | CommandError::LeaderConfigured { error, .. }
            | CommandError::SquadImagePreparationFailed { error, .. } => error.stage(),
            CommandError::AgentDefinitionDeclined { .. }
            | CommandError::AuthoringWorkspaceReadOnly { .. }
            | CommandError::SeedExists { .. } => PREFLIGHT,
            CommandError::ProjectAgentImageUnavailable { .. } | CommandError::RepoTree(_) => STEP,
            CommandError::Data(DataError::ProfileLockBusy) => PREFLIGHT,
            CommandError::CommandSecretsLost => PREFLIGHT,
            CommandError::WorkItem(_) => PREFLIGHT,
            CommandError::DraftSync(_) => STEP,
            CommandError::Edit(_) => STEP,

            CommandError::MergeConflict { .. } | CommandError::MergeTargetDirty { .. } => MERGE,

            CommandError::Engine(e)
                if e.is_native_capability_unavailable()
                    || matches!(
                        e,
                        EngineError::AwManifest(_)
                            | EngineError::SystemPromptArgumentTooLong { .. }
                            | EngineError::AgentModeConflict { .. }
                            | EngineError::AgentModeUnsupported { .. }
                            | EngineError::AgentProjectsDisabled { .. }
                            | EngineError::SkillDeliveryUnsupported { .. }
                            | EngineError::SkillDestinationConflict { .. }
                    ) =>
            {
                PREFLIGHT
            }
            // A workflow the user must fix is refused before anything runs.
            CommandError::Data(e) | CommandError::Engine(EngineError::Data(e))
                if e.refusal_code().is_some() =>
            {
                PREFLIGHT
            }
            CommandError::Engine(EngineError::UnknownAgent { .. })
            | CommandError::Engine(EngineError::AgentDefinitionUntrusted { .. })
            | CommandError::WorktreeExists { .. }
            | CommandError::UnknownCommand { .. }
            | CommandError::ProcessScopedSetting { .. }
            | CommandError::NotAvailableForFrontend { .. }
            | CommandError::UnknownFlag { .. }
            | CommandError::MissingRequiredFlag { .. }
            | CommandError::MissingRequiredArgument { .. }
            | CommandError::UnexpectedArgument { .. }
            | CommandError::MutuallyExclusive { .. }
            | CommandError::InvalidFlagValue { .. }
            | CommandError::InvalidArgumentValue { .. }
            | CommandError::CommandBoxParse(_)
            | CommandError::MissingRemoteAddress
            | CommandError::MissingApiKey
            | CommandError::ApiWorkdirNotFound { .. }
            | CommandError::ApiWorkdirRootInvalid { .. }
            | CommandError::DaemonNotRunning
            | CommandError::DaemonAlreadyRunning { .. }
            | CommandError::DaemonNoFeatures
            | CommandError::DaemonHttpStatus { .. }
            | CommandError::SessionInvalidType { .. }
            | CommandError::SessionWorkdirRequired
            | CommandError::SessionWorkdirUnresolvable { .. }
            | CommandError::SessionWorkdirNotAllowed { .. }
            | CommandError::SessionRepoUrlRequired
            | CommandError::SessionRepoUrlEmpty
            | CommandError::SessionRepoUrlInvalidScheme { .. }
            | CommandError::SessionFieldRemoteOnly { .. }
            | CommandError::SessionFieldRequiresBranch { .. }
            | CommandError::SessionRefInvalid { .. }
            | CommandError::SessionAgentsInvalid { .. }
            | CommandError::SessionAgentUnknown { .. }
            | CommandError::GitAuthUnsupportedUrl { .. }
            | CommandError::GitAuthUnsupportedPlatform
            | CommandError::GitAuthInvalid { .. }
            | CommandError::SnapshotInvalid { .. }
            | CommandError::SnapshotMethodUnavailable { .. }
            | CommandError::SnapshotNotFound { .. }
            | CommandError::SnapshotIncomplete { .. }
            | CommandError::SnapshotEmptyRepository
            | CommandError::SnapshotWorkspaceChanged { .. }
            | CommandError::SnapshotsOwnerOnly
            | CommandError::LeaseRequired
            | CommandError::LeaseLost
            | CommandError::LeaseOwnerOnly
            | CommandError::SnapshotsNotEnabled
            | CommandError::SessionCleanupPending
            | CommandError::SnapshotLeaseLost { .. }
            | CommandError::SnapshotPending { .. }
            | CommandError::SnapshotReleaseBusy
            | CommandError::RemoteSessionMissing
            | CommandError::WorkItemNotFound { .. }
            | CommandError::SpecTemplateMissing { .. }
            | CommandError::InvalidOverlaySpec { .. }
            | CommandError::UnknownConfigField { .. }
            | CommandError::InteractiveInputUnavailable { .. }
            | CommandError::PresetAnswerMissing { .. }
            | CommandError::AmbiguousWorkflowFile { .. }
            | CommandError::WorkflowFileNotFound { .. }
            | CommandError::PrerequisiteWideningRefused { .. }
            | CommandError::PrerequisiteFlagUnsupported { .. }
            | CommandError::ReadOnlyWorkspaceUnsupported { .. }
            | CommandError::OptionPending { .. }
            | CommandError::AgentNotFound { .. }
            | CommandError::AgentNoLongerRunning { .. }
            | CommandError::AgentNotRunning { .. }
            | CommandError::AgentReplaced { .. }
            | CommandError::AgentAmbiguous { .. }
            | CommandError::AgentReferenceEmpty
            | CommandError::NotImplemented(_)
            | CommandError::NativeCapabilityUnavailable(_)
            | CommandError::InvalidRequest(_)
            | CommandError::HostSettingsBudget(_) => PREFLIGHT,

            CommandError::AutomationFailed { .. } => STEP,
            CommandError::WorktreeGitMountUnsupported { .. } => PREFLIGHT,
            CommandError::CheckoutNameConflict { .. } => PREFLIGHT,
            CommandError::Engine(source) => source.stage(),
            CommandError::RuntimeWaitFailed(_)
            | CommandError::ProfileOutputIncomplete
            | CommandError::Data(_)
            | CommandError::Aborted
            | CommandError::RemoteTimeout
            | CommandError::RemoteConnectionRefused(_)
            | CommandError::RemoteHttpStatus { .. }
            | CommandError::MalformedSseEvent(_)
            | CommandError::RemoteTransport(_)
            | CommandError::RemoteSessionKillFailed { .. }
            | CommandError::AgentOwnerGone { .. }
            | CommandError::Other(_) => STEP,
        }
    }

    /// The code of a project failure, `None` for every other failure.
    pub fn project_code(&self) -> Option<ProjectErrorCode> {
        use ProjectErrorCode as P;
        Some(match self {
            CommandError::ProjectNotFound { .. } => P::ProjectNotFound,
            CommandError::ProjectUnavailable { code, .. } => *code,
            CommandError::ProjectNeedsApproval { .. } => P::ProjectNeedsApproval,
            CommandError::ProjectRevisionConflict { .. } => P::ProjectRevisionConflict,
            CommandError::ProjectBindingUnauthorized { .. } => P::ProjectBindingUnauthorized,
            CommandError::ProjectBindingUnavailable { .. } => P::ProjectBindingUnavailable,
            CommandError::ProjectSetupMissing { .. } => P::ProjectSetupMissing,
            CommandError::ProjectSetupNotProjectOwned => P::ProjectSetupNotProjectOwned,
            CommandError::ProjectRuntimeUnsupported { .. } => P::ProjectRuntimeUnsupported,
            CommandError::ProjectPromptUndeliverable { .. } => P::ProjectPromptUndeliverable,
            CommandError::ProjectAgentDirsUnsupported { .. } => P::ProjectAgentDirsUnsupported,
            CommandError::ProjectPlanMissing => P::ProjectPlanMissing,
            CommandError::ProjectContextScope => P::ProjectContextScope,
            CommandError::ProjectObserverForbidden => P::ProjectObserverForbidden,
            CommandError::ProjectRemoteMissing { .. } => P::ProjectRemoteMissing,
            CommandError::ProjectLeaseUnsupported => P::ProjectLeaseUnsupported,
            CommandError::ProjectInUse { .. } => P::ProjectInUse,
            CommandError::ProjectWorktreePlainDirectory { .. } => P::ProjectWorktreePlainDirectory,
            CommandError::ProjectAgentImageUnavailable { .. } => P::ProjectAgentImageUnavailable,
            CommandError::Project(e) => e.code,
            _ => return None,
        })
    }

    /// A stable snake_case code for this failure, reported by the API as
    /// `result.failure.code` (WI 0137 §1) so clients stop matching message
    /// text.
    ///
    /// One code per variant, spelled after the variant. Where WI 0138's HTTP
    /// error vocabulary already names the condition, its spelling wins
    /// (`unknown_subcommand`, `unknown_flag`, `forbidden_workdir`), so a
    /// client decodes both with one table. The wrappers `Engine` and `Data`
    /// carry lower-layer failures that are not the client's to act on and
    /// report `internal`, except the two agent-definition failures that are;
    /// `Other` is the untyped catch-all and is `internal` too. `Aborted`
    /// reports `aborted`, the same word as its `outcome` (a cancel request
    /// is `cancelled`, assigned by the queue worker). Codes for outcomes that
    /// are not `CommandError`s (`step_failed`, `teardown_failed`,
    /// `push_failed`, `setup_failed`, `cancelled`) live in
    /// `crate::data::fs::api_db::failure_codes`. Exhaustive on purpose: a
    /// new variant must pick its code here.
    pub fn code(&self) -> &str {
        use crate::data::fs::api_db::failure_codes as outcome_codes;
        match self {
            Self::Relayed(error) => &error.code,
            Self::Startup { source, .. } => source.code(),
            Self::QueueCheckout(error) | Self::QueuePick(error) => match error {
                crate::data::worker::queue::PickError::Taken => "taken",
                crate::data::worker::queue::PickError::Ineligible(_) => "ineligible",
                crate::data::worker::queue::PickError::Failed(_) => match self {
                    Self::QueuePick(_) => "queue_pick_failed",
                    _ => "queue_checkout_failed",
                },
            },
            Self::CapacitySavedNotApplied { .. } => "capacity_saved_not_applied",
            CommandError::ProjectNotFound { .. }
            | CommandError::ProjectUnavailable { .. }
            | CommandError::ProjectNeedsApproval { .. }
            | CommandError::ProjectRevisionConflict { .. }
            | CommandError::ProjectBindingUnauthorized { .. }
            | CommandError::ProjectBindingUnavailable { .. }
            | CommandError::ProjectSetupMissing { .. }
            | CommandError::ProjectSetupNotProjectOwned
            | CommandError::ProjectRuntimeUnsupported { .. }
            | CommandError::ProjectPromptUndeliverable { .. }
            | CommandError::ProjectAgentDirsUnsupported { .. }
            | CommandError::ProjectPlanMissing
            | CommandError::ProjectContextScope
            | CommandError::ProjectObserverForbidden
            | CommandError::ProjectRemoteMissing { .. }
            | CommandError::ProjectLeaseUnsupported
            | CommandError::ProjectInUse { .. }
            | CommandError::ProjectWorktreePlainDirectory { .. }
            | CommandError::ProjectAgentImageUnavailable { .. }
            | CommandError::Project(_) => self
                .project_code()
                .map_or(outcome_codes::INTERNAL, ProjectErrorCode::as_str),
            CommandError::SettingsProfileBusy(_)
            | CommandError::Data(DataError::ProfileLockBusy) => {
                crate::data::agent_failure::SETTINGS_PROFILE_BUSY
            }
            CommandError::NativeSessionNotFound => {
                crate::data::agent_failure::NATIVE_SESSION_NOT_FOUND
            }
            CommandError::CredentialsChanged { .. } => {
                crate::data::agent_failure::CREDENTIALS_CHANGED
            }
            CommandError::ProfileOwnerRequired => "forbidden",
            CommandError::WorkflowRepoScope { .. } => "workflow_repo_scope",
            CommandError::LeaseWorkflowRefused { .. } => "lease_workflow_refused",
            CommandError::WorkflowAcpFallbackRefused { .. } => "workflow_acp_fallback_refused",
            CommandError::WorkflowAcpUnsupported { .. } => "workflow_acp_unsupported",
            CommandError::AgentDockerfilesMissing { .. } => "agent_dockerfiles_missing",
            CommandError::AgentPoolKeysCollide { .. } => "agent_pool_keys_collide",
            CommandError::AgentPoolDockerfilesMissing { .. } => "agent_pool_dockerfiles_missing",
            CommandError::DefaultLeaderInvalid { .. } => "default_leader_invalid",
            CommandError::SquadLeaderMissing { .. } => "squad_leader_missing",
            CommandError::SquadTaskAgentInvalid { .. } => "squad_task_agent_invalid",
            CommandError::SquadTaskContextMismatch { .. } => "squad_task_context_mismatch",
            CommandError::SquadLegacyRecipesRefused { .. } => "squad_legacy_recipes_refused",
            CommandError::SquadAgentImageNotPrepared { .. } => "squad_agent_image_not_prepared",
            CommandError::SquadProjectWorkflowUnsupported { .. } => {
                "squad_project_workflow_unsupported"
            }
            CommandError::DynamicLeaderAborted => "dynamic_leader_aborted",
            CommandError::DynamicLeaderFailed { .. } => "dynamic_leader_failed",
            CommandError::DynamicLeaderExited { .. } => "dynamic_leader_exited",
            CommandError::LeaderVerdictInvalid { .. } => "leader_verdict_invalid",
            CommandError::LeaderProceedRefused { .. } => "leader_proceed_refused",
            CommandError::WorkflowRepairExhausted { error, .. }
            | CommandError::LeaderConfigured { error, .. }
            | CommandError::SquadImagePreparationFailed { error, .. } => error.code(),
            CommandError::AgentDefinitionDeclined { .. } => "agent_definition_declined",
            CommandError::AuthoringWorkspaceReadOnly { .. } => "authoring_workspace_read_only",
            CommandError::SeedExists { .. } => "seed_exists",
            CommandError::RepoTree(_) => "repo_write_refused",
            CommandError::Engine(EngineError::UnknownAgent { .. }) => failure_codes::UNKNOWN_AGENT,
            CommandError::Engine(EngineError::AgentDefinitionUntrusted { .. }) => {
                failure_codes::AGENT_UNTRUSTED
            }
            CommandError::Engine(EngineError::AgentModeConflict { .. }) => {
                crate::data::agent_failure::AGENT_MODE_CONFLICT
            }
            CommandError::Engine(EngineError::AgentModeUnsupported { .. }) => {
                crate::data::agent_failure::AGENT_MODE_UNSUPPORTED
            }
            CommandError::Engine(e) if e.is_native_capability_unavailable() => {
                crate::data::agent_failure::NATIVE_CAPABILITY_UNAVAILABLE
            }
            CommandError::Data(e) | CommandError::Engine(EngineError::Data(e)) => {
                e.refusal_code().unwrap_or(outcome_codes::INTERNAL)
            }
            CommandError::Engine(error) => error.code(),
            CommandError::Other(_) => outcome_codes::INTERNAL,

            CommandError::ProcessScopedSetting { .. } => "process_scoped_setting",
            CommandError::RuntimeWaitFailed(_) => crate::data::agent_failure::RUNTIME_WAIT_FAILED,
            CommandError::WorktreeGitMountUnsupported { .. } => "worktree_git_mount_unsupported",
            CommandError::ProfileOutputIncomplete => crate::data::agent_failure::OUTPUT_INCOMPLETE,
            CommandError::InvalidRequest(_) => "invalid_request",
            CommandError::HostSettingsBudget(_) => {
                crate::data::host_settings_report::HOST_SETTINGS_BUDGET_EXCEEDED
            }
            CommandError::NativeCapabilityUnavailable(_) => {
                crate::data::agent_failure::NATIVE_CAPABILITY_UNAVAILABLE
            }
            CommandError::AutomationFailed { code, .. } => crate::data::agent_failure::ALL
                .iter()
                .copied()
                .find(|known| known == code)
                .unwrap_or(crate::data::agent_failure::AGENT_TURN_FAILED),
            CommandError::UnknownCommand { .. } => failure_codes::UNKNOWN_SUBCOMMAND,
            CommandError::NotAvailableForFrontend { .. } => "not_available_for_frontend",
            CommandError::UnknownFlag { .. } => failure_codes::UNKNOWN_FLAG,
            CommandError::MissingRequiredFlag { .. } => "missing_required_flag",
            CommandError::MissingRequiredArgument { .. } => "missing_required_argument",
            CommandError::UnexpectedArgument { .. } => "unexpected_argument",
            CommandError::MutuallyExclusive { .. } => "mutually_exclusive_flags",
            CommandError::InvalidFlagValue { .. } => "invalid_flag_value",
            CommandError::InvalidArgumentValue { argument, .. } if argument == "prompt" => {
                "invalid_request"
            }
            CommandError::InvalidArgumentValue { .. } => "invalid_argument_value",
            CommandError::CommandBoxParse(_) => "command_box_parse_failed",

            CommandError::Aborted => outcome_codes::ABORTED,
            CommandError::CheckoutNameConflict { .. } => "checkout_name_conflict",
            CommandError::MergeConflict { .. } => failure_codes::MERGE_CONFLICT,
            CommandError::MergeTargetDirty { .. } => failure_codes::MERGE_TARGET_DIRTY,
            CommandError::WorktreeExists { .. } => failure_codes::WORKTREE_EXISTS,

            CommandError::MissingRemoteAddress => "missing_remote_address",
            CommandError::MissingApiKey => "missing_api_key",
            CommandError::RemoteTimeout => "remote_timeout",
            CommandError::RemoteConnectionRefused(_) => "remote_connection_refused",
            CommandError::RemoteHttpStatus { .. } => "remote_http_status",
            CommandError::MalformedSseEvent(_) => "malformed_sse_event",
            CommandError::RemoteTransport(_) => "remote_transport_failed",

            CommandError::ApiWorkdirNotFound { .. } => "api_workdir_not_found",
            CommandError::ApiWorkdirRootInvalid { .. } => "api_workdir_root_invalid",
            CommandError::DaemonNotRunning => "daemon_not_running",
            CommandError::DaemonAlreadyRunning { .. } => "daemon_already_running",
            CommandError::DaemonNoFeatures => "daemon_no_features",
            CommandError::DaemonHttpStatus { .. } => "daemon_http_status",

            CommandError::SessionInvalidType { .. } => "session_invalid_type",
            CommandError::SessionWorkdirRequired => "session_workdir_required",
            CommandError::SessionWorkdirUnresolvable { .. } => "session_workdir_unresolvable",
            CommandError::SessionWorkdirNotAllowed { .. } => failure_codes::FORBIDDEN_WORKDIR,
            CommandError::SessionRepoUrlRequired => "session_repo_url_required",
            CommandError::SessionRepoUrlEmpty => "session_repo_url_empty",
            CommandError::SessionRepoUrlInvalidScheme { .. } => "session_repo_url_invalid_scheme",
            CommandError::SessionFieldRemoteOnly { .. } => "session_field_remote_only",
            CommandError::SessionFieldRequiresBranch { .. } => "session_field_requires_branch",
            CommandError::SessionRefInvalid { .. } => "session_ref_invalid",
            CommandError::SessionAgentsInvalid { .. } => "session_agents_invalid",
            CommandError::SessionAgentUnknown { .. } => "session_agent_unknown",
            CommandError::GitAuthUnsupportedUrl { .. } => "git_auth_unsupported_url",
            CommandError::GitAuthUnsupportedPlatform => "git_auth_unsupported_platform",
            CommandError::GitAuthInvalid { .. } => "invalid_git_auth",
            CommandError::GitAuthFailed { .. } => outcome_codes::GIT_AUTH_FAILED,
            CommandError::CredentialsLost => outcome_codes::CREDENTIALS_LOST,
            CommandError::SnapshotInvalid { .. } => "snapshot_invalid",
            CommandError::SnapshotMethodUnavailable { .. } => "snapshot_method_unavailable",
            CommandError::SnapshotNotFound { .. } => "snapshot_not_found",
            CommandError::SnapshotIncomplete { .. } => "snapshot_incomplete",
            CommandError::SnapshotEmptyRepository => "snapshot_empty_repository",
            CommandError::SnapshotWorkspaceChanged { .. } => "snapshot_workspace_changed",
            CommandError::SnapshotsOwnerOnly | CommandError::LeaseOwnerOnly => "forbidden",
            CommandError::LeaseRequired => "lease_required",
            CommandError::LeaseLost => "lease_lost",
            CommandError::SnapshotsNotEnabled => "snapshots_not_enabled",
            CommandError::SessionCleanupPending => "session_cleanup_pending",
            CommandError::SnapshotLeaseLost { .. } => "lease_lost",
            CommandError::SnapshotPending { .. } => "snapshot_pending",
            CommandError::SnapshotReleaseBusy => "worker_busy",
            CommandError::SnapshotRemoteFailed { code, .. } => code,
            CommandError::CommandSecretsLost => "secrets_lost",

            CommandError::RemoteSessionMissing => "remote_session_missing",
            CommandError::RemoteSessionKillFailed { .. } => "remote_session_kill_failed",

            CommandError::WorkItem(e) => e.code(),
            CommandError::Edit(_) => "edit_failed",
            CommandError::DraftSync(_) => "work_item_sync_failed",
            CommandError::WorkItemNotFound { .. } => "work_item_not_found",
            CommandError::SpecTemplateMissing { .. } => "spec_template_missing",
            CommandError::InvalidOverlaySpec { .. } => "invalid_overlay_spec",
            CommandError::UnknownConfigField { .. } => "unknown_config_field",
            CommandError::InteractiveInputUnavailable { .. } => "interactive_input_unavailable",
            CommandError::PresetAnswerMissing { .. } => "preset_answer_missing",
            CommandError::WorkflowFileNotFound { .. } => "workflow_file_not_found",
            CommandError::AmbiguousWorkflowFile { .. } => "workflow_file_ambiguous",

            CommandError::WorkflowPrerequisitesUnresolved { .. } => {
                failure_codes::WORKFLOW_PREREQUISITES_UNRESOLVED
            }
            CommandError::PrerequisiteWideningRefused { .. } => "prerequisite_widening_refused",
            CommandError::PrerequisiteFlagUnsupported { .. } => "prerequisite_flag_unsupported",
            CommandError::ReadOnlyWorkspaceUnsupported { .. } => "read_only_workspace_unsupported",
            CommandError::OptionPending { .. } => failure_codes::INVALID_REQUEST,

            CommandError::AgentNotFound { .. } => "agent_not_found",
            CommandError::AgentNoLongerRunning { .. } => "agent_no_longer_running",
            CommandError::AgentNotRunning { .. } => "agent_not_running",
            CommandError::AgentReplaced { .. } => "agent_replaced",
            CommandError::AgentAmbiguous { .. } => "agent_ambiguous",
            CommandError::AgentReferenceEmpty => "agent_reference_empty",
            CommandError::AgentOwnerGone { .. } => "agent_owner_gone",

            CommandError::NotImplemented(_) => "not_implemented",
        }
    }
}

impl From<crate::command::work_item::WorkItemError> for CommandError {
    fn from(err: crate::command::work_item::WorkItemError) -> Self {
        CommandError::WorkItem(err)
    }
}

impl From<crate::command::work_item::draft_sync::DraftSyncError> for CommandError {
    fn from(err: crate::command::work_item::draft_sync::DraftSyncError) -> Self {
        CommandError::DraftSync(err)
    }
}

#[cfg(test)]
mod engine_crossing_tests {
    use super::*;

    #[test]
    fn a_command_error_crosses_the_engine_unchanged() {
        let engine = EngineError::from(CommandError::ProfileOwnerRequired);
        assert_eq!(engine.to_string(), "owner-local profile access required");
        assert!(matches!(
            CommandError::from(engine),
            CommandError::ProfileOwnerRequired
        ));
    }
}

#[cfg(test)]
mod http_status_tests {
    use super::*;

    fn project_code_named(code: &str) -> Option<ProjectErrorCode> {
        serde_json::from_value(serde_json::Value::String(code.into())).ok()
    }

    /// One code, one HTTP status: a command failure whose code is also a
    /// project code reports that project code's status, whichever type
    /// carries it.
    #[test]
    fn a_code_shared_with_a_project_code_has_its_status() {
        let image = || CommandError::ProjectAgentImageUnavailable {
            name: "demo".into(),
            source: Box::new(EngineError::Other("build failed".into())),
        };
        let mut errors = vec![
            image(),
            CommandError::LeaderConfigured {
                origin: "config".into(),
                fix: "pass --leader".into(),
                error: Box::new(image()),
            },
            CommandError::InvalidRequest("bad".into()),
            CommandError::InvalidArgumentValue {
                command: vec!["exec".into()],
                argument: "prompt".into(),
                reason: "empty".into(),
            },
            CommandError::OptionPending {
                command: vec!["exec".into()],
                option: None,
            },
            CommandError::ProjectPlanMissing,
            CommandError::ProjectContextScope,
            CommandError::ProjectObserverForbidden,
            CommandError::ProjectLeaseUnsupported,
            CommandError::ProjectSetupNotProjectOwned,
            CommandError::ProjectInUse {
                name: "demo".into(),
                sessions: 1,
            },
            CommandError::Project(ProjectOpErrorData {
                code: ProjectErrorCode::InvalidRequest,
                message: "bad".into(),
            }),
            CommandError::Project(ProjectOpErrorData {
                code: ProjectErrorCode::NotFound,
                message: "gone".into(),
            }),
        ];
        errors.extend(crate::data::agent_failure::ALL.iter().map(|code| {
            CommandError::AutomationFailed {
                code: (*code).into(),
                message: String::new(),
                automation: None,
                final_message: None,
            }
        }));
        let mut shared = 0;
        for error in &errors {
            let Some(project) = project_code_named(error.code()) else {
                continue;
            };
            shared += 1;
            assert_eq!(
                error.http_status(),
                project.http_status(),
                "{} ({error:?})",
                error.code()
            );
        }
        assert!(
            shared >= 13,
            "every listed project-coded failure was checked"
        );
    }
}

impl From<crate::command::commands::squad::supervisor::SquadStartError> for CommandError {
    fn from(error: crate::command::commands::squad::supervisor::SquadStartError) -> Self {
        use crate::command::commands::squad::supervisor::SquadStartError;
        match error {
            SquadStartError::RuntimeUnavailable(message) => {
                Self::NativeCapabilityUnavailable(message)
            }
            SquadStartError::Other(message) => Self::Other(message),
            SquadStartError::Command(error) => *error,
        }
    }
}

#[cfg(test)]
mod propagation_tests {
    use super::*;

    #[test]
    fn squad_sources_keep_their_classification() {
        let error = CommandError::from(
            crate::command::commands::squad::supervisor::SquadStartError::RuntimeUnavailable(
                "select a container runtime".into(),
            ),
        );
        assert_eq!(
            (error.code(), error.http_status()),
            ("native_capability_unavailable", 409)
        );
        assert_eq!(
            error.to_string(),
            "native capability unavailable: select a container runtime"
        );
    }

    /// A refused queue pick keeps its typed reason and classification rather
    /// than Debug text (`queue pick: Taken`) reported as an internal failure.
    #[test]
    fn queue_pick_refusals_keep_their_typed_classification() {
        use crate::data::worker::queue::PickError;
        let taken = CommandError::QueuePick(PickError::Taken);
        assert_eq!(
            taken.to_string(),
            "queue pick: the work item was taken by another worker"
        );
        assert_eq!((taken.code(), taken.http_status()), ("taken", 409));
        let ineligible = CommandError::QueuePick(PickError::Ineligible("closed".into()));
        assert_eq!(
            (ineligible.code(), ineligible.http_status()),
            ("ineligible", 409)
        );
        let failed = CommandError::QueuePick(PickError::Failed("server down".into()));
        assert_eq!(
            (failed.code(), failed.exit_code(), failed.stage()),
            ("queue_pick_failed", 1, "preflight")
        );
        assert_eq!(failed.to_string(), "queue pick: server down");
    }

    #[test]
    fn a_snapshot_that_cannot_be_taken_says_why() {
        use crate::data::workspace_snapshot::SnapshotGap;
        for (reason, name) in [
            (SnapshotGap::SparseCheckout, "sparse_checkout"),
            (SnapshotGap::SubmoduleChanges, "submodule_changes"),
            (SnapshotGap::NestedRepository, "nested_repository"),
        ] {
            let path = "lib/x".to_string();
            let error = CommandError::from(EngineError::SnapshotIncomplete { path, reason });
            assert_eq!(
                (error.code(), error.http_status(), error.details()),
                (
                    "snapshot_incomplete",
                    409,
                    Some(serde_json::json!({ "path": "lib/x", "reason": name }))
                )
            );
        }
        let path = "f".to_string();
        for (error, code) in [
            (
                EngineError::SnapshotEmptyRepository,
                "snapshot_empty_repository",
            ),
            (
                EngineError::SnapshotWorkspaceChanged { path },
                "snapshot_workspace_changed",
            ),
        ] {
            let error = CommandError::from(error);
            assert_eq!((error.code(), error.http_status()), (code, 409));
            assert_eq!((error.exit_code(), error.stage()), (1, "preflight"));
        }
    }

    #[test]
    fn startup_context_keeps_its_typed_cause() {
        let source = EngineError::UnknownAgent {
            name: "missing".into(),
            first_party: vec![],
            custom: vec![],
            notes: vec![],
        };
        let error = crate::command::startup::command_error(
            anyhow::Error::new(source).context("failed to start"),
        );
        assert_eq!(
            (
                error.code(),
                error.exit_code(),
                error.http_status(),
                error.stage()
            ),
            ("unknown_agent", 4, 404, "preflight")
        );
        assert!(error.to_string().contains("failed to start"));
    }
}
