//! The key table: the single source of truth for every leaf config key.
//!
//! One row per leaf of the config tree. File validation (unknown keys, scope,
//! value shape), the built-in defaults layer, merge behaviour, `config show`
//! data, masking, live-reload classification, derived environment-variable
//! names and the generated docs table all come from [`CONFIG_KEYS`].
//!
//! Layer 0: the rows *are* the config schema.

use std::collections::BTreeMap;

use serde_json::Value;

/// Which files a key may appear in. `Task` includes repo and global; `Repo`
/// includes global.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum KeyScope {
    ProjectMeta,
    Global,
    Repo,
    Task,
}

impl KeyScope {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::ProjectMeta => "project metadata",
            Self::Global => "global",
            Self::Repo => "repo",
            Self::Task => "task",
        }
    }

    /// The files a key of this scope may appear in, for error messages.
    pub fn allowed_files(self) -> &'static str {
        match self {
            Self::ProjectMeta => "a project config file",
            Self::Global => "the global config file (<AWMAN_HOME>/config.json)",
            Self::Repo => {
                "the global, project or repo config file (<AWMAN_HOME>/config.json, <AWMAN_HOME>/projects/<directory>/config.json, <repo>/.awman/config.json)"
            }
            Self::Task => {
                "the global, project, repo or squad task config file (<AWMAN_HOME>/config.json, \
                 <repo>/.awman/config.json, <AWMAN_HOME>/squad/tasks/<name>/config.json)"
            }
        }
    }
}

/// The kind of file a key was found in.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum FileKind {
    Project,
    Global,
    Repo,
    Task,
}

impl FileKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Project => "a project config file",
            Self::Global => "the global config file",
            Self::Repo => "a repo config file",
            Self::Task => "a squad task config file",
        }
    }

    /// Whether a key of `scope` may appear in a file of this kind.
    pub fn admits(self, scope: KeyScope) -> bool {
        match self {
            Self::Global => matches!(scope, KeyScope::Global | KeyScope::Repo | KeyScope::Task),
            Self::Project => matches!(
                scope,
                KeyScope::ProjectMeta | KeyScope::Repo | KeyScope::Task
            ),
            Self::Repo => matches!(scope, KeyScope::Repo | KeyScope::Task),
            Self::Task => matches!(scope, KeyScope::Task),
        }
    }
}

/// What a leaf value is. Drives parsing of `--set`/env/`config set` input,
/// validation of file values, and the docs "type" column.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ValueKind {
    Bool,
    /// Inclusive bounds; `None` = unbounded on that side.
    Int {
        min: Option<i64>,
        max: Option<i64>,
    },
    String,
    /// Closed set of lowercase / snake_case spellings.
    Enum(&'static [&'static str]),
    /// `"500ms" | "30s" | "15m" | "2h"`.
    Duration,
    /// `"512MiB" | "4GiB"`. Binary units only.
    Size,
    /// Comma-separated on `--set`/env/`config set`; a JSON array in files.
    StringList,
    IntList,
    /// `k=v,k2=v2` on scalar input; a JSON object of strings in files.
    StringMap,
    /// Opaque typed JSON (`ImageSourceSpec`, `RegistryHostConfig`, …): shown
    /// as a summary, never settable through `--set`/env/`config set`.
    Object,
}

impl ValueKind {
    /// The docs "type" column.
    pub fn describe(&self) -> String {
        match self {
            Self::Bool => "bool".into(),
            Self::Int { min, max } => match (min, max) {
                (Some(lo), Some(hi)) => format!("int {lo}..{hi}"),
                (Some(lo), None) => format!("int ≥ {lo}"),
                (None, Some(hi)) => format!("int ≤ {hi}"),
                (None, None) => "int".into(),
            },
            Self::String => "string".into(),
            Self::Enum(values) => format!("enum `{}`", values.join("\\|")),
            Self::Duration => "duration".into(),
            Self::Size => "size".into(),
            Self::StringList => "list<string>".into(),
            Self::IntList => "list<int>".into(),
            Self::StringMap => "map<string,string>".into(),
            Self::Object => "object".into(),
        }
    }
}

/// How a key combines across layers. Scalars always replace.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Merge {
    Replace,
    /// Arrays only: concatenate in precedence order, dedupe by trimmed value.
    Concat,
}

/// One leaf key. `path` segments are `camelCase`; a `*` segment is a
/// user-chosen name (`workServers.*.url`), validated by [`MAP_NAME`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ConfigKey {
    pub path: &'static str,
    pub kind: ValueKind,
    /// JSON literal text of the built-in default (`"null"`, `"\"30s\""`,
    /// `"[]"`, `"{}"`, `"2"`). Parsed by [`ConfigKey::default_value`].
    pub default: &'static str,
    pub scope: KeyScope,
    /// Masked in every output (`config show/get`, `GET /v1/config`, logs).
    pub sensitive: bool,
    /// A running daemon picks it up on `POST /v1/config/reload`.
    pub live: bool,
    pub merge: Merge,
    /// One sentence; the docs "meaning" column.
    pub doc: &'static str,
}

/// `[a-z0-9][a-z0-9_-]{0,62}` — the default shape a `*` segment may take.
/// Host-settings agent slots use the agent definition's name contract instead.
pub const MAP_NAME: &str = "[a-z0-9][a-z0-9_-]{0,62}";

/// Process variables the derived names may never collide with.
pub const RESERVED_ENV: &[&str] = &[
    "AWMAN_HOME",
    "AWMAN_REMOTE_SESSION",
    "AWMAN_LEASE_CREDENTIAL_FILE",
    "AWMAN_GIT_CREDENTIAL_SOCKET",
    "AWMAN_TEST_ISOLATION",
    "AWMAN_TEST_DOCKER",
    "AWMAN_TEST_APPLE_CONTAINER",
    "AWMAN_TEST_BUILTIN",
    "AWMAN_TEST_LINEAR_API_URL",
];

/// Whether `name` matches [`MAP_NAME`].
pub fn is_valid_map_name(name: &str) -> bool {
    let bytes = name.as_bytes();
    let ok_first = |b: u8| b.is_ascii_lowercase() || b.is_ascii_digit();
    let ok_rest = |b: u8| ok_first(b) || b == b'_' || b == b'-';
    !bytes.is_empty()
        && bytes.len() <= 63
        && ok_first(bytes[0])
        && bytes[1..].iter().all(|b| ok_rest(*b))
}

/// The duplicate-detection form of a map name: `-` folded to `_`.
pub fn fold_map_name(name: &str) -> String {
    name.replace('-', "_")
}

/// Map-specific name contracts live here so files, merged maps and overrides agree.
fn validate_map_member(pattern: &str, path: &str, name: &str) -> Result<(), KeyError> {
    if pattern == "agents.hostSettings.overrides" {
        return super::agent_definition::validate_agent_file_stem(name).map_err(|reason| {
            KeyError::Value {
                path: path.into(),
                reason,
            }
        });
    }
    if !is_valid_map_name(name) {
        return Err(KeyError::Name {
            path: path.into(),
            name: name.into(),
        });
    }
    Ok(())
}

const fn row(
    path: &'static str,
    kind: ValueKind,
    default: &'static str,
    scope: KeyScope,
    live: bool,
    doc: &'static str,
) -> ConfigKey {
    ConfigKey {
        path,
        kind,
        default,
        scope,
        sensitive: false,
        live,
        merge: Merge::Replace,
        doc,
    }
}

const fn int(min: Option<i64>, max: Option<i64>) -> ValueKind {
    ValueKind::Int { min, max }
}

const HOST_COPY_ENTRIES: ValueKind = int(
    Some(super::host_settings::HostCopyPolicy::MIN_ENTRIES as i64),
    Some(super::host_settings::HostCopyPolicy::MAX_ENTRIES as i64),
);
const POSITIVE: ValueKind = int(Some(1), None);
const CREDENTIAL_USE: ValueKind = ValueKind::Enum(&["ask", "allow", "deny"]);
const INTERACTION: ValueKind = ValueKind::Enum(&["interactive", "headless"]);

use KeyScope::{Global, Repo, Task};
use ValueKind::{Bool, Duration, Object, Size, StringList, StringMap};

/// Every leaf, in `config show` display order.
pub const CONFIG_KEYS: &[ConfigKey] = &[
    row("project.schemaVersion", ValueKind::Int { min: Some(1), max: None }, "null", KeyScope::ProjectMeta, false, "Project metadata schema version."),
    row("project.id", ValueKind::String, "null", KeyScope::ProjectMeta, false, "Stable project UUID."),
    row("project.name", ValueKind::String, "null", KeyScope::ProjectMeta, false, "Project display name."),
    row("project.repos", Object, "null", KeyScope::ProjectMeta, false, "Ordered repository bindings (managed by project operations)."),
    row("project.primaryRepoId", ValueKind::String, "null", KeyScope::ProjectMeta, false, "Default primary binding UUID."),
    row("project.setupSource", ValueKind::Enum(&["primaryRepo", "project"]), "null", KeyScope::ProjectMeta, false, "One source for the complete project setup."),
    row("skills.setupDir", ValueKind::String, "null", Repo, false, "Primary repository setup skill folder, relative to the repository root."),
    // agents
    row(
        "agents.default",
        ValueKind::String,
        "null",
        Task,
        false,
        "Agent used when no --agent flag names one.",
    ),
    row(
        "agents.stuckTimeout",
        Duration,
        "\"30s\"",
        Task,
        false,
        "Inactivity after which an agent is reported as stuck.",
    ),
    row(
        "agents.launchMode",
        ValueKind::Enum(&["stdio", "acp"]),
        "\"stdio\"",
        Task,
        false,
        "How an agent process is connected to awman.",
    ),
    row(
        "agents.acpFallback",
        ValueKind::Enum(&["stdio", "error"]),
        "\"error\"",
        Repo,
        false,
        "What to do when ACP is requested for an agent that does not support it.",
    ),
    row(
        "agents.flags.*",
        StringList,
        "[]",
        Task,
        false,
        "Extra arguments appended to the named agent's launch command.",
    ),
    row(
        "agents.yolo.disallowedTools",
        StringList,
        "[]",
        Task,
        false,
        "Tools an agent may not use in yolo mode.",
    ),
    row(
        "agents.auth.mode",
        ValueKind::Enum(&["keychain", "passthrough", "none"]),
        "\"keychain\"",
        Repo,
        false,
        "How host credentials are injected into agent containers.",
    ),
    row(
        "agents.auth.refresh.enabled",
        Bool,
        "true",
        Global,
        false,
        "Refresh agent credentials while an agent runs.",
    ),
    row(
        "agents.auth.refresh.threshold",
        Duration,
        "\"20m\"",
        Global,
        false,
        "Refresh a credential when it expires sooner than this.",
    ),
    row(
        "agents.auth.refresh.tick",
        Duration,
        "\"60s\"",
        Global,
        false,
        "How often credential expiry is checked.",
    ),
    row(
        "agents.programStatus.enabled",
        Bool,
        "true",
        Repo,
        false,
        "Collect program status from agents.",
    ),
    row("agents.hostSettings.maxBytes", Size, "\"128MiB\"", Repo, false,
        "Most bytes of one agent settings directory copied into a session (1KiB to 64GiB)."),
    row("agents.hostSettings.maxEntries", HOST_COPY_ENTRIES, "5000", Repo, false,
        "Most files and folders of one agent settings directory copied into a session."),
    row("agents.hostSettings.overrides.*.maxBytes", Size, "null", Repo, false,
        "Byte limit for the named agent's settings copy."),
    row("agents.hostSettings.overrides.*.maxEntries", HOST_COPY_ENTRIES, "null", Repo, false,
        "Entry limit for the named agent's settings copy."),
    row("agents.hostSettings.overrides.*.exclude", StringList, "[]", Repo, false,
        "HOME-relative files or folders of the named agent's settings that are not copied."),
    // Snapshotted at launch (`live: false`): an active execution keeps the
    // budgets it started with. `1s..1h`; drain must not exceed cancel.
    row(
        "agents.automation.startupTimeout",
        Duration,
        "\"120s\"",
        Task,
        false,
        "How long an automation launch may take to become ready for a task (1s to 1h).",
    ),
    row(
        "agents.automation.cancelTimeout",
        Duration,
        "\"20s\"",
        Task,
        false,
        "Total time to stop an owned agent after cancellation is accepted (1s to 1h).",
    ),
    row(
        "agents.automation.outputDrainTimeout",
        Duration,
        "\"5s\"",
        Task,
        false,
        "How long to collect remaining output after an agent exits; at most the cancel timeout.",
    ),
    // runtime
    row(
        "runtime.kind",
        ValueKind::Enum(&["docker", "apple", "builtin"]),
        "\"docker\"",
        Global,
        false,
        "Agent runtime; `builtin` is experimental.",
    ),
    row(
        "runtime.baseImage",
        ValueKind::String,
        "null",
        Repo,
        false,
        "Base image tag for setup and teardown containers.",
    ),
    row(
        "runtime.dockerfile",
        ValueKind::String,
        "\"Dockerfile.dev\"",
        Repo,
        false,
        "Dockerfile, relative to the repo root, that agent images are built from.",
    ),
    row(
        "runtime.builtin.stateDir",
        ValueKind::String,
        "null",
        Global,
        false,
        "Absolute private state directory of the builtin runtime (default <AWMAN_HOME>/builtin).",
    ),
    row(
        "runtime.builtin.vcpus",
        int(Some(1), Some(255)),
        "4",
        Repo,
        true,
        "Whole vCPUs per builtin agent VM.",
    ),
    row(
        "runtime.builtin.memory",
        Size,
        "\"4GiB\"",
        Repo,
        false,
        "Guest memory per builtin agent VM (at least 128MiB).",
    ),
    row(
        "runtime.builtin.rootDisk",
        Size,
        "\"30GiB\"",
        Repo,
        false,
        "Writable root disk per builtin agent VM (at least 256MiB).",
    ),
    row(
        "runtime.builtin.mountQuota",
        Size,
        "\"30GiB\"",
        Repo,
        false,
        "How much a builtin guest may add to each host mount (at least 1MiB).",
    ),
    row(
        "runtime.builtin.builder.enabled",
        Bool,
        "false",
        Repo,
        false,
        "Let awman ready build missing builtin images locally.",
    ),
    row(
        "runtime.builtin.imageSource",
        Object,
        "null",
        Repo,
        false,
        "Where awman ready acquires builtin images that are not cached.",
    ),
    row(
        "runtime.builtin.images.*",
        Object,
        "{}",
        Repo,
        false,
        "Per-image source overrides keyed by awman image tag.",
    ),
    row(
        "runtime.builtin.registries.*",
        Object,
        "{}",
        Repo,
        false,
        "Registry host settings keyed by host[:port].",
    ),
    row(
        "runtime.builtin.network.mode",
        ValueKind::Enum(&["none", "allowlist", "public"]),
        "null",
        Repo,
        false,
        "Builtin guest network policy; a repo may only narrow the global one.",
    ),
    row(
        "runtime.builtin.network.allow",
        StringList,
        "null",
        Repo,
        false,
        "Names a builtin guest may reach in allowlist mode.",
    ),
    row(
        super::host_access::DEPRECATED_HOST_PORTS_KEY,
        ValueKind::IntList,
        "null",
        Repo,
        false,
        "Deprecated: use network.hostPorts, which wins when one file sets both.",
    ),
    row(
        "runtime.builtin.network.nameservers",
        StringList,
        "null",
        Repo,
        false,
        "DNS servers a builtin guest uses.",
    ),
    row(
        "runtime.builtin.network.trustHostCas",
        Bool,
        "null",
        Repo,
        false,
        "Install the host's trusted CA certificates in builtin guests.",
    ),
    // network
    row(
        super::host_access::HOST_PORTS_KEY,
        ValueKind::IntList,
        "null",
        Repo,
        false,
        "Host ports an agent may use as host.awman.internal:<port>; a repo may only narrow the global list. Enforced on the builtin runtime only.",
    ),
    // overlays
    ConfigKey {
        merge: Merge::Concat,
        ..row(
            "overlays",
            StringList,
            "[]",
            Task,
            false,
            "Overlays applied to every agent container; layers add to each other.",
        )
    },
    // workItems
    row(
        "workItems.dir",
        ValueKind::String,
        "\"aspec/work-items\"",
        Repo,
        true,
        "Work items directory, relative to the repo root.",
    ),
    row(
        "workItems.template",
        ValueKind::String,
        "null",
        Repo,
        false,
        "Work item template (default <dir>/0000-template.md).",
    ),
    row(
        "workItems.source",
        ValueKind::String,
        "null",
        Repo,
        false,
        "Default work item source: local, github, linear, or a trusted http provider.",
    ),
    row(
        "workItems.github.repository",
        ValueKind::String,
        "null",
        Repo,
        false,
        "GitHub owner/repo for work items (default: the repository's origin).",
    ),
    row(
        "workItems.linear.teamId",
        ValueKind::String,
        "null",
        Repo,
        false,
        "Linear team UUID used when new spec creates an issue.",
    ),
    row(
        "workItems.providers.*.baseUrl",
        ValueKind::String,
        "null",
        Global,
        false,
        "Base URL for a trusted HTTP work item provider.",
    ),
    row(
        "workItems.providers.*.tokenEnv",
        ValueKind::String,
        "null",
        Global,
        false,
        "Environment variable containing the HTTP provider token.",
    ),
    // workflows
    row(
        "workflows.maxConcurrentSteps",
        POSITIVE,
        "null",
        Task,
        false,
        "Cap on concurrently running workflow steps (null = unlimited).",
    ),
    row(
        "workflows.prerequisites.preflight",
        ValueKind::Enum(&["warn", "off"]),
        "\"warn\"",
        Task,
        false,
        "Whether workflow prerequisites are checked before a run.",
    ),
    row(
        "workflows.prerequisites.unresolved",
        ValueKind::Enum(&["warn", "fail"]),
        "null",
        Task,
        false,
        "What an unresolved prerequisite does (null = frontend default).",
    ),
    row(
        "workflows.prerequisites.gitIdentity.use",
        CREDENTIAL_USE,
        "\"ask\"",
        Task,
        false,
        "Whether workflows may use a git identity.",
    ),
    row(
        "workflows.prerequisites.gitIdentity.name",
        ValueKind::String,
        "null",
        Task,
        false,
        "Fixed git author name for workflows.",
    ),
    row(
        "workflows.prerequisites.gitIdentity.email",
        ValueKind::String,
        "null",
        Task,
        false,
        "Fixed git author email for workflows.",
    ),
    row(
        "workflows.prerequisites.ssh.use",
        CREDENTIAL_USE,
        "\"ask\"",
        Task,
        false,
        "Whether workflows may use an SSH key.",
    ),
    row(
        "workflows.prerequisites.ssh.key",
        ValueKind::String,
        "null",
        Task,
        false,
        "SSH key under ~/.ssh offered to workflows.",
    ),
    row(
        "workflows.prerequisites.githubToken.use",
        CREDENTIAL_USE,
        "\"ask\"",
        Task,
        false,
        "Whether workflows may use a GitHub token.",
    ),
    row(
        "workflows.prerequisites.githubToken.envVars",
        StringList,
        "[]",
        Task,
        true,
        "Host variables a GitHub token is read from (empty = GH_TOKEN, GITHUB_TOKEN).",
    ),
    row(
        "workflows.prerequisites.githubToken.verify",
        Bool,
        "true",
        Task,
        false,
        "Verify a GitHub token before a run.",
    ),
    row(
        "workflows.prerequisites.githubToken.acquire.argv",
        StringList,
        "null",
        Global,
        false,
        "Command that prints a GitHub token.",
    ),
    row(
        "workflows.prerequisites.githubToken.acquire.timeout",
        Duration,
        "\"30s\"",
        Global,
        false,
        "How long the token command may run (at most 300s).",
    ),
    row(
        "workflows.prerequisites.githubToken.acquire.refresh",
        ValueKind::Enum(&["start", "before_teardown"]),
        "\"start\"",
        Global,
        false,
        "When the token command runs.",
    ),
    row(
        "workflows.prerequisites.allowApiClientGrants",
        Bool,
        "false",
        Global,
        false,
        "Let API clients rely on stored prerequisite grants.",
    ),
    row(
        "workflows.dynamic.defaultLeader",
        ValueKind::String,
        "null",
        Task,
        true,
        "Default dynamic-workflow leader as agent::model.",
    ),
    row(
        "workflows.dynamic.agentsToModels.*",
        StringList,
        "[]",
        Task,
        true,
        "Models a dynamic-workflow leader may schedule for the named agent.",
    ),
    ConfigKey {
        merge: Merge::Concat,
        ..row(
            "workflows.dynamic.guidance",
            StringList,
            "[]",
            Task,
            true,
            "Instructions the dynamic-workflow leader follows; layers add (at most 50).",
        )
    },
    ConfigKey {
        merge: Merge::Concat,
        ..row(
            "workspace.excludedDirs",
            StringList,
            "[]",
            Repo,
            false,
            "Mount-root-relative directories hidden from the agent's live workspace view; layers add, none removes.",
        )
    },
    ConfigKey {
        merge: Merge::Concat,
        ..row(
            "workspace.excludedFiles",
            StringList,
            "[]",
            Repo,
            false,
            "Mount-root-relative files hidden from the agent's live workspace view; layers add, none removes.",
        )
    },
    // worktree
    row(
        "worktree.naming.prefix", ValueKind::String, "\"awman\"", Repo, false,
        "Prefix of generated branch and worktree names; empty for none. Enter it without the separator (connor, not connor/).",
    ),
    row(
        "worktree.naming.prefixSeparator", ValueKind::Enum(&["/", ".", "-", "_"]), "\"/\"", Repo, false,
        "Separator between prefix and name: /, ., -, or _.",
    ),
    row(
        "worktree.naming.partSeparator", ValueKind::Enum(&["-", "_", "."]), "\"-\"", Repo, false,
        "Separator between name parts and before a numeric collision suffix: -, _, or ..",
    ),
    row(
        "worktree.onDirtyMergeTarget",
        ValueKind::Enum(&["ask", "commit", "stash", "fail"]),
        "\"ask\"",
        Repo,
        false,
        "What to do when the merge target has uncommitted changes.",
    ),
    row(
        "worktree.mergeFix.onFailure",
        ValueKind::Enum(&["ask", "agent", "keep"]),
        "\"ask\"",
        Repo,
        false,
        "What to do when merging a worktree branch fails.",
    ),
    row(
        "worktree.mergeFix.promptTemplate",
        ValueKind::String,
        "null",
        Repo,
        false,
        "Prompt template, relative to the repo root, for the merge-fix agent.",
    ),
    // tui
    row(
        "tui.scrollbackLines",
        int(Some(0), None),
        "10000",
        Repo,
        false,
        "Scrollback lines kept per container terminal.",
    ),
    row(
        "tui.backend",
        ValueKind::Enum(&["auto", "daemon", "builtin"]),
        "\"auto\"",
        Repo,
        false,
        "Where the TUI runs commands: automatic selection, the daemon, or the builtin backend.",
    ),
    row(
        "tui.programStatus.emit",
        Bool,
        "true",
        Repo,
        false,
        "Emit program status from the TUI.",
    ),
    row(
        "tui.worker.enabled",
        Bool,
        "false",
        Repo,
        false,
        "Enable the TUI work queue panel (Ctrl+Q) and an instance-owned manual worker.",
    ),
    row(
        "tui.integrations.*",
        Object,
        "{}",
        Repo,
        false,
        "Integration-specific TUI settings keyed by integration name.",
    ),
    row(
        "tui.integrations.*.enabled",
        ValueKind::Enum(&["auto", "on", "off"]),
        "\"auto\"",
        Repo,
        false,
        "Whether this TUI integration is selected automatically, enabled, or disabled.",
    ),
    // daemon
    row(
        "daemon.maxConcurrentJobs",
        POSITIVE,
        "8",
        Global,
        true,
        "Jobs the daemon runs at once.",
    ),
    row(
        "daemon.verboseSetup",
        Bool,
        "false",
        Global,
        true,
        "Log session setup in detail.",
    ),
    row(
        "daemon.terminal.cols",
        POSITIVE,
        "120",
        Global,
        true,
        "Default daemon terminal width.",
    ),
    row(
        "daemon.terminal.rows",
        POSITIVE,
        "40",
        Global,
        true,
        "Default daemon terminal height.",
    ),
    row(
        "daemon.terminal.remoteInput",
        Bool,
        "false",
        Global,
        true,
        "Accept terminal input from network clients.",
    ),
    row(
        "daemon.network.listeners.*.enabled",
        Bool,
        "false",
        Global,
        true,
        "Serve the API on the network listener.",
    ),
    row(
        "daemon.network.listeners.*.listen",
        ValueKind::String,
        "null",
        Global,
        false,
        "host:port the API listener binds; changing it needs a daemon restart.",
    ),
    row(
        "daemon.network.listeners.*.tlsSans",
        StringList,
        "[]",
        Global,
        true,
        "Extra names in the listener's TLS certificate.",
    ),
    row(
        "daemon.network.listeners.*.features",
        StringList,
        "[]",
        Global,
        true,
        "Features served on the network listener.",
    ),
    row(
        "daemon.network.listeners.*.transport",
        ValueKind::Enum(&["tls"]),
        "\"tls\"",
        Global,
        true,
        "Listener transport.",
    ),
    row(
        "daemon.features.squad.enabled",
        Bool,
        "false",
        Global,
        true,
        "Run the squad scheduler.",
    ),
    row(
        "daemon.features.squad.maxConcurrentJobs",
        POSITIVE,
        "1",
        Global,
        true,
        "Squad runs at once.",
    ),
    row(
        "daemon.features.squad.maxConcurrentEvaluations",
        POSITIVE,
        "2",
        Global,
        true,
        "Squad evaluations at once.",
    ),
    row(
        "daemon.features.squad.envPersistence",
        ValueKind::Enum(&["keychain", "none"]),
        "\"keychain\"",
        Global,
        true,
        "Where the squad daemon persists pushed task environment.",
    ),
    row(
        "daemon.features.worker.enabled",
        Bool,
        "false",
        Global,
        true,
        "Run the worker feature.",
    ),
    row(
        "daemon.features.worker.maxConcurrentJobs",
        POSITIVE,
        "2",
        Global,
        true,
        "Worker jobs at once.",
    ),
    row(
        "daemon.features.worker.snapshotMethod",
        ValueKind::Enum(&["git-refs"]),
        "\"git-refs\"",
        Global,
        true,
        "How new workspace snapshots are stored.",
    ),
    row(
        "daemon.features.worker.push.enabled",
        Bool,
        "true",
        Global,
        true,
        "Accept jobs pushed by API clients.",
    ),
    row(
        "daemon.features.worker.push.interaction",
        INTERACTION,
        "\"headless\"",
        Global,
        true,
        "Default interaction of pushed jobs.",
    ),
    row(
        "daemon.features.worker.push.allowOverride",
        Bool,
        "true",
        Global,
        true,
        "Let a pushed job choose its own interaction.",
    ),
    row(
        "daemon.features.worker.push.workDirs.allow",
        StringList,
        "[]",
        Global,
        true,
        "Directories pushed jobs may run in.",
    ),
    row(
        "daemon.features.worker.push.workDirs.roots",
        StringList,
        "[]",
        Global,
        true,
        "Directories whose children pushed jobs may run in.",
    ),
    row(
        "daemon.features.worker.pull.enabled",
        Bool,
        "true",
        Global,
        true,
        "Register enabled work servers and claim eligible work items.",
    ),
    row(
        "daemon.features.worker.pull.interaction",
        INTERACTION,
        "\"interactive\"",
        Global,
        true,
        "Default interaction for pulled jobs.",
    ),
    row(
        "daemon.features.worker.pull.allowOverride",
        Bool,
        "true",
        Global,
        true,
        "Allow work items and server entries to override pull interaction.",
    ),
    row(
        "daemon.features.worker.pull.workRoot",
        ValueKind::String,
        "null",
        Global,
        true,
        "Root for pulled-job checkouts; null uses <data>/worker.",
    ),
    row(
        "daemon.features.engine.enabled",
        Bool,
        "false",
        Global,
        true,
        "Serve engine instances from the daemon.",
    ),
    row(
        "daemon.features.engine.allowEphemeral",
        Bool,
        "true",
        Global,
        true,
        "Allow the daemon to start the engine feature on demand.",
    ),
    row(
        "daemon.features.engine.idleTimeout",
        Duration,
        "\"15m\"",
        Global,
        true,
        "Idle time after which an unused on-demand engine stops.",
    ),
    row(
        "daemon.features.engine.maxConcurrentJobs",
        POSITIVE,
        "8",
        Global,
        true,
        "Engine jobs the daemon runs at once.",
    ),
    // workServers
    row(
        "workServers.*.url",
        ValueKind::String,
        "null",
        Global,
        true,
        "Base URL of a linked work server; required for every entry.",
    ),
    row(
        "workServers.*.enabled",
        Bool,
        "true",
        Global,
        true,
        "Whether this work server is enabled.",
    ),
    row(
        "workServers.*.claim",
        ValueKind::Enum(&["auto", "manual"]),
        "\"auto\"",
        Global,
        true,
        "Claim automatically or wait for a person to pick work items.",
    ),
    row(
        "workServers.*.maxConcurrentJobs",
        POSITIVE,
        "1",
        Global,
        true,
        "Maximum concurrent jobs claimed from this server.",
    ),
    row(
        "workServers.*.interaction",
        INTERACTION,
        "null",
        Global,
        true,
        "Optional interaction override for this server's jobs.",
    ),
    row(
        "workServers.*.labels",
        StringMap,
        "{}",
        Global,
        true,
        "Owner-configured worker labels for this server.",
    ),
    row(
        "workServers.*.labels.*",
        ValueKind::String,
        "null",
        Global,
        true,
        "One owner-configured worker label; awman/ is reserved.",
    ),
    row(
        "workServers.*.imageBudget.maxImages",
        POSITIVE,
        "null",
        Global,
        true,
        "Most lease-built images the worker keeps (20 when imageBudget is unset); oldest unused go first.",
    ),
    row(
        "workServers.*.imageBudget.maxBytes",
        Size,
        "null",
        Global,
        true,
        "Most total bytes of lease-built images the worker keeps; unlimited when unset.",
    ),
    row(
        "workServers.*.allowEnv",
        StringList,
        "[]",
        Global,
        true,
        "Worker environment variables a lease from this server may request with env(NAME).",
    ),
    row(
        "workServers.*.allowSkills",
        StringList,
        "[]",
        Global,
        true,
        "Installed skills outside the default library a lease from this server may request with skill(name).",
    ),
    // remote
    row(
        "remote.default",
        ValueKind::String,
        "null",
        Global,
        false,
        "Target used when --remote names none.",
    ),
    row(
        "remote.targets.*.url",
        ValueKind::String,
        "null",
        Global,
        false,
        "Target API URL (https://host:port); required for every entry.",
    ),
    ConfigKey {
        sensitive: true,
        ..row(
            "remote.targets.*.apiKey",
            ValueKind::String,
            "null",
            Global,
            false,
            "Bearer API key for the target.",
        )
    },
];

/// Old leaf path → new leaf path (+ an example value when the type changed).
///
/// Read only by [`KeyError::Unknown`] construction. Never consulted for
/// input: an old key fails validation like any unknown key, and the hint
/// only tells the user where it went. Delete this table one release after
/// the item that introduced it ships.
pub const MOVED_KEYS: &[(&str, &str, Option<&str>)] = &[
    ("default_agent", "agents.default", None),
    ("agent", "agents.default", None),
    ("agentStuckTimeout", "agents.stuckTimeout", Some("\"30s\"")),
    ("launchMode", "agents.launchMode", None),
    ("launchModeFallback", "agents.acpFallback", None),
    ("agentFlags", "agents.flags", None),
    ("yoloDisallowedTools", "agents.yolo.disallowedTools", None),
    ("auth", "agents.auth.mode", None),
    ("authRefresh", "agents.auth.refresh", None),
    (
        "authRefresh.thresholdMinutes",
        "agents.auth.refresh.threshold",
        Some("\"20m\""),
    ),
    (
        "authRefresh.tickSeconds",
        "agents.auth.refresh.tick",
        Some("\"60s\""),
    ),
    (
        "runtime",
        "runtime.kind",
        Some("\"docker\" | \"apple\" | \"builtin\""),
    ),
    ("baseImage", "runtime.baseImage", None),
    ("dockerfile", "runtime.dockerfile", None),
    ("builtin", "runtime.builtin", None),
    (
        "builtin.memoryMib",
        "runtime.builtin.memory",
        Some("\"4GiB\""),
    ),
    (
        "builtin.rootDiskMib",
        "runtime.builtin.rootDisk",
        Some("\"30GiB\""),
    ),
    (
        "builtin.mountQuotaMib",
        "runtime.builtin.mountQuota",
        Some("\"30GiB\""),
    ),
    ("work_items", "workItems", None),
    ("maxConcurrentAgents", "workflows.maxConcurrentSteps", None),
    (
        "workflows.dynamic.maxConcurrentSteps",
        "workflows.maxConcurrentSteps",
        None,
    ),
    ("dynamicWorkflows", "workflows.dynamic", None),
    (
        "workflows.prerequisites.githubToken.acquire.timeoutSecs",
        "workflows.prerequisites.githubToken.acquire.timeout",
        Some("\"30s\""),
    ),
    ("terminal_scrollback_lines", "tui.scrollbackLines", None),
    ("workers", "daemon.maxConcurrentJobs", None),
    ("api", "daemon.features.worker.push", None),
    (
        "api.key",
        "(removed) use `awman daemon api keys.create`",
        None,
    ),
    (
        "api.apiKey",
        "(removed) use `awman daemon api keys.create`",
        None,
    ),
    (
        "api.workDirs",
        "daemon.features.worker.push.workDirs.allow",
        None,
    ),
    (
        "api.workDirRoots",
        "daemon.features.worker.push.workDirs.roots",
        None,
    ),
    (
        "api.alwaysNonInteractive",
        "daemon.features.worker.push.allowOverride",
        Some("false (with interaction: \"headless\")"),
    ),
    (
        "squad.maxConcurrentEvaluations",
        "daemon.features.squad.maxConcurrentEvaluations",
        None,
    ),
    ("squad", "daemon.features.squad", None),
    (
        "squad.port",
        "(removed) squad is served by the daemon's local listener",
        None,
    ),
    (
        "squad.bind",
        "(removed) squad is served by the daemon's local listener",
        None,
    ),
    (
        "squad.envPersistence",
        "daemon.features.squad.envPersistence",
        None,
    ),
    (
        "squad.agentsToModels",
        "workflows.dynamic.agentsToModels",
        None,
    ),
    (
        "squad.defaultLeader",
        "workflows.dynamic.defaultLeader",
        None,
    ),
    ("squad.guidance", "workflows.dynamic.guidance", None),
    ("squad.workflows", "workflows", None),
    (
        "remote.defaultAddr",
        "remote.targets.<name>.url (and remote.default = <name>)",
        None,
    ),
    ("remote.defaultAPIKey", "remote.targets.<name>.apiKey", None),
    (
        "worker.workRoot",
        "daemon.features.worker.pull.workRoot",
        None,
    ),
    ("worker.servers", "workServers", None),
    ("remote.savedDirs", "(removed)", None),
    ("auto_agent_auth_accepted", "(removed)", None),
    ("envPassthrough", "overlays (env(VAR) entries)", None),
];

/// The hint for an unknown path: the longest [`MOVED_KEYS`] entry that is the
/// path itself or one of its prefixes. `""` when none matches.
pub fn moved_hint(path: &str) -> String {
    moved_entry(path).map(render_moved).unwrap_or_default()
}

type MovedEntry = (&'static str, &'static str, Option<&'static str>);

fn moved_entry(path: &str) -> Option<&'static MovedEntry> {
    MOVED_KEYS
        .iter()
        .filter(|(old, _, _)| path == *old || path.starts_with(&format!("{old}.")))
        .max_by_key(|(old, _, _)| old.len())
}

fn render_moved(entry: &MovedEntry) -> String {
    let (old, new, example) = entry;
    match example {
        Some(example) => format!("; `{old}` moved to `{new}` ({example})"),
        None if new.starts_with('(') => format!("; `{old}` was removed {new}"),
        None => format!("; `{old}` moved to `{new}`"),
    }
}

/// The hint for an unknown key holding `value`: the most specific
/// [`MOVED_KEYS`] entries for the key and every path inside it, so
/// `{"squad": {"guidance": […]}}` names `workflows.dynamic.guidance`, not
/// just the block.
pub fn moved_hint_for_value(path: &str, value: &Value) -> String {
    let mut paths = vec![path.to_string()];
    let mut stack = vec![(path.to_string(), value)];
    while let Some((prefix, node)) = stack.pop() {
        if let Some(object) = node.as_object() {
            for (name, child) in object {
                let child_path = format!("{prefix}.{name}");
                paths.push(child_path.clone());
                stack.push((child_path, child));
            }
        }
    }
    let own = moved_entry(path);
    let mut entries: Vec<&MovedEntry> = Vec::new();
    for p in &paths {
        if let Some(entry) = moved_entry(p) {
            if !entries.iter().any(|e| e.0 == entry.0) {
                entries.push(entry);
            }
        }
    }
    // Prefer the specific entries inside the block over the block's own.
    if entries.len() > 1 {
        entries.retain(|e| Some(*e) != own);
    }
    entries.sort_by_key(|e| e.0);
    entries.into_iter().map(render_moved).collect()
}

/// A key-table error. Every config validation message comes from here.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum KeyError {
    #[error("unknown config key `{path}`{location}; valid keys here: {}{moved}", siblings.join(", "))]
    Unknown {
        path: String,
        /// `""` or ` in <file>`.
        location: String,
        siblings: Vec<&'static str>,
        /// `""` or `; \`old\` moved to \`new\` ("30s")`.
        moved: String,
    },
    #[error("`{path}` may only be set in {allowed} (found in {found})")]
    Scope {
        path: String,
        allowed: &'static str,
        found: &'static str,
    },
    #[error("invalid value for `{path}`: {reason}")]
    Value { path: String, reason: String },
    #[error("invalid name `{name}` in `{path}`: must match {MAP_NAME}")]
    Name { path: String, name: String },
    #[error("`{a}` and `{b}` differ only by `-` versus `_`")]
    DuplicateName { a: String, b: String },
    #[error("`{path}` is an object; edit it in the config file")]
    ObjectNotSettable { path: String },
    /// `runtime.kind` names the removed Docker Sandboxes runtime (either
    /// spelling). Typed, so startup can present it as a removal (a fatal TUI
    /// modal) rather than as a generic invalid value. `env_var` names the
    /// environment variable it came from, which must be cleared.
    #[error("{}", super::runtime::retired_runtime_message(.path, .value, .env_var.as_deref()))]
    RetiredRuntime {
        path: String,
        value: String,
        env_var: Option<String>,
    },
}

impl KeyError {
    /// An unknown-key error for `path` (concrete), listing what is valid next
    /// to it and the moved-to hint.
    pub fn unknown(path: &str) -> Self {
        let parent = path.rsplit_once('.').map(|(p, _)| p).unwrap_or("");
        Self::Unknown {
            path: path.to_string(),
            location: String::new(),
            siblings: siblings(parent),
            moved: moved_hint(path),
        }
    }

    /// Attach the file the error was found in.
    pub fn in_file(mut self, file: &std::path::Path) -> Self {
        if let Self::Unknown { location, .. } = &mut self {
            *location = format!(" in {}", file.display());
        }
        self
    }
}

impl ConfigKey {
    pub fn default_value(&self) -> Value {
        serde_json::from_str(self.default).expect("key table defaults are valid JSON")
    }

    /// Whether the key has an environment-variable form (objects do not).
    pub fn has_env(&self) -> bool {
        self.kind != ValueKind::Object
            && !matches!(self.path, "workServers.*.labels.*" | "skills.setupDir")
    }

    /// `AWMAN_` + SCREAMING_SNAKE(path), `*` kept as a placeholder:
    /// `agents.stuckTimeout` → `AWMAN_AGENTS_STUCK_TIMEOUT`,
    /// `workServers.*.url` → `AWMAN_WORK_SERVERS_*_URL`.
    pub fn env_pattern(&self) -> String {
        let mut out = String::from("AWMAN");
        for segment in self.path.split('.') {
            out.push('_');
            out.push_str(&screaming_snake(segment));
        }
        out
    }

    /// The concrete env name for a map entry: each `*` → upper(name) with
    /// `-` → `_`, in order.
    pub fn env_name(&self, names: &[&str]) -> String {
        let mut names = names.iter();
        let mut out = String::from("AWMAN");
        for segment in self.path.split('.') {
            out.push('_');
            if segment == "*" {
                let name = names.next().copied().unwrap_or("*");
                out.push_str(&name.to_ascii_uppercase().replace('-', "_"));
            } else {
                out.push_str(&screaming_snake(segment));
            }
        }
        out
    }

    /// Whether the path contains a user-chosen `*` segment.
    pub fn is_map_member(&self) -> bool {
        self.path.split('.').any(|s| s == "*")
    }

    /// First path segment.
    pub fn section(&self) -> &'static str {
        self.path.split('.').next().unwrap_or(self.path)
    }

    /// Whether `*` segments of this row are free-form (any non-empty JSON
    /// key) rather than [`MAP_NAME`]. This is used for image tags
    /// (`awman-x:latest`), registry hosts (`ghcr.io`) and the namespaced key
    /// under `workServers.*.labels` (which has no per-key env form).
    fn free_form_names(&self) -> bool {
        matches!(
            self.path,
            "runtime.builtin.images.*" | "runtime.builtin.registries.*" | "workServers.*.labels.*"
        )
    }
}

fn screaming_snake(segment: &str) -> String {
    let mut out = String::new();
    for (i, c) in segment.chars().enumerate() {
        if c.is_ascii_uppercase() && i > 0 {
            out.push('_');
        }
        out.push(c.to_ascii_uppercase());
    }
    out
}

/// A concrete path bound to its row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedKey {
    pub key: &'static ConfigKey,
    /// The concrete path as given.
    pub path: String,
    /// Bound `*` segments, in order.
    pub names: Vec<String>,
}

/// Whether a concrete path matches a row pattern, collecting `*` bindings.
fn match_pattern(pattern: &str, segments: &[&str]) -> Option<Vec<String>> {
    let parts: Vec<&str> = pattern.split('.').collect();
    if parts.len() != segments.len() {
        return None;
    }
    let mut names = Vec::new();
    for (p, s) in parts.iter().zip(segments) {
        if *p == "*" {
            names.push((*s).to_string());
        } else if p != s {
            return None;
        }
    }
    Some(names)
}

/// Split a concrete dotted path into its segments. A free-form object-map
/// member (an image tag or a registry host such as `ghcr.io`) may itself
/// contain dots, so everything after such a map's prefix is one segment.
pub fn path_segments(path: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let mut pattern = String::new();
    let mut rest = path;
    while !rest.is_empty() {
        let star = join(&pattern, "*");
        if CONFIG_KEYS
            .iter()
            .any(|k| k.path == star && k.free_form_names())
        {
            out.push(rest.to_string());
            return out;
        }
        let (segment, tail) = rest.split_once('.').unwrap_or((rest, ""));
        let literal = join(&pattern, segment);
        pattern = if is_known_pattern(&literal) {
            literal
        } else {
            star
        };
        out.push(segment.to_string());
        rest = tail;
    }
    out
}

/// Resolve a concrete dotted path (`workServers.infact.url`) to its row and
/// the bound `*` names. Rejects names that fail [`MAP_NAME`].
pub fn resolve(path: &str) -> Result<ResolvedKey, KeyError> {
    if super::retired::is_retired_squad_setting(path) {
        return Err(KeyError::Value {
            path: path.to_string(),
            reason: "Squad runs are always interactive".into(),
        });
    }
    let owned = path_segments(path);
    let segments: Vec<&str> = owned.iter().map(String::as_str).collect();
    for key in CONFIG_KEYS {
        if let Some(names) = match_pattern(key.path, &segments) {
            if key.path == "workServers.*.labels.*" {
                if !is_valid_map_name(&names[0]) || names[1].is_empty() {
                    return Err(KeyError::Name {
                        path: path.to_string(),
                        name: names
                            .iter()
                            .find(|n| !is_valid_map_name(n))
                            .cloned()
                            .unwrap_or_default(),
                    });
                }
            } else if key.path.starts_with("agents.hostSettings.overrides.*.") {
                validate_map_member("agents.hostSettings.overrides", path, &names[0])?;
            } else if !key.free_form_names() {
                if let Some(bad) = names.iter().find(|n| !is_valid_map_name(n)) {
                    return Err(KeyError::Name {
                        path: path.to_string(),
                        name: bad.clone(),
                    });
                }
            }
            return Ok(ResolvedKey {
                key,
                path: path.to_string(),
                names,
            });
        }
    }
    Err(KeyError::unknown(path))
}

/// Whether a concrete config key is applied by a running daemon on reload.
/// Unknown keys return `false` (callers can use [`resolve`] for diagnostics).
pub fn is_live(path: &str) -> bool {
    resolve(path).is_ok_and(|resolved| resolved.key.live)
}

/// Whether `pattern` (a row path, or a prefix of one) has children, i.e. is a
/// section or map rather than a leaf.
fn pattern_is_branch(pattern: &str) -> bool {
    let prefix = format!("{pattern}.");
    CONFIG_KEYS.iter().any(|k| k.path.starts_with(&prefix))
}

/// The row-pattern form of a concrete path prefix: map-name positions become
/// `*`. `None` when the prefix names nothing in the table.
pub fn pattern_of(concrete: &str) -> Option<String> {
    if concrete.is_empty() {
        return Some(String::new());
    }
    let mut pattern = String::new();
    for segment in concrete.split('.') {
        let literal = join(&pattern, segment);
        let star = join(&pattern, "*");
        pattern = if is_known_pattern(&literal) {
            literal
        } else if is_known_pattern(&star) {
            star
        } else {
            return None;
        };
    }
    Some(pattern)
}

fn join(prefix: &str, segment: &str) -> String {
    if prefix.is_empty() {
        segment.to_string()
    } else {
        format!("{prefix}.{segment}")
    }
}

fn is_known_pattern(pattern: &str) -> bool {
    CONFIG_KEYS.iter().any(|k| k.path == pattern) || pattern_is_branch(pattern)
}

/// Valid children of a concrete object path, for unknown-key errors. A map
/// level answers `<name>`.
pub fn siblings(path_prefix: &str) -> Vec<&'static str> {
    let Some(pattern) = pattern_of(path_prefix) else {
        return Vec::new();
    };
    let prefix = if pattern.is_empty() {
        String::new()
    } else {
        format!("{pattern}.")
    };
    let mut out: Vec<&'static str> = CONFIG_KEYS
        .iter()
        .filter_map(|k| k.path.strip_prefix(prefix.as_str()))
        .map(|rest| rest.split('.').next().unwrap_or(rest))
        .map(|child| if child == "*" { "<name>" } else { child })
        .collect();
    out.sort_unstable();
    out.dedup();
    out
}

/// Resolve an environment variable name to a key (and bound names).
///
/// `known_names` answers the map keys present in the merged file config for
/// a map's section path (`workServers`, `remote.targets`), so a `*` segment
/// splits unambiguously: the middle is compared case-insensitively with `-`
/// and `_` folded. No match → a new entry named by the lower-cased middle.
pub fn resolve_env(var: &str, known_names: &dyn Fn(&str) -> Vec<String>) -> Option<ResolvedKey> {
    let mut best: Option<(bool, usize, ResolvedKey)> = None;
    for key in CONFIG_KEYS.iter().filter(|k| k.has_env()) {
        let pattern = key.env_pattern();
        let Some((prefix, suffix)) = pattern.split_once('*') else {
            if pattern == var {
                return Some(ResolvedKey {
                    key,
                    path: key.path.to_string(),
                    names: Vec::new(),
                });
            }
            continue;
        };
        if suffix.contains('*') || !var.starts_with(prefix) || !var.ends_with(suffix) {
            continue;
        }
        if var.len() <= prefix.len() + suffix.len() {
            continue;
        }
        let middle = &var[prefix.len()..var.len() - suffix.len()];
        let section = key.path.split(".*").next().unwrap_or("");
        let known = known_names(section)
            .into_iter()
            .find(|n| fold_map_name(n).eq_ignore_ascii_case(middle));
        let matched_known = known.is_some();
        let name = known.unwrap_or_else(|| middle.to_ascii_lowercase());
        let path = key.path.replacen('*', &name, 1);
        let candidate = ResolvedKey {
            key,
            path,
            names: vec![name],
        };
        // Prefer a known name, then the longest literal suffix.
        let rank = (matched_known, suffix.len());
        if best.as_ref().is_none_or(|(k, s, _)| rank > (*k, *s)) {
            best = Some((rank.0, rank.1, candidate));
        }
    }
    best.map(|(_, _, r)| r)
}

/// Parse scalar/list input (`--set`, env, `config set`) by `kind`. The
/// literal `null` resets the key to its default.
pub fn parse_input(key: &ConfigKey, raw: &str) -> Result<Value, KeyError> {
    if key.scope == KeyScope::ProjectMeta {
        return Err(KeyError::Scope {
            path: key.path.into(),
            allowed: "typed project operations",
            found: "environment/--set/config set",
        });
    }
    let invalid = |reason: String| KeyError::Value {
        path: key.path.to_string(),
        reason,
    };
    let trimmed = raw.trim();
    if trimmed == "null" {
        return Ok(Value::Null);
    }
    let value = match key.kind {
        ValueKind::Bool => match trimmed {
            "true" => Value::Bool(true),
            "false" => Value::Bool(false),
            other => return Err(invalid(format!("expected true or false, got {other:?}"))),
        },
        ValueKind::Int { .. } => {
            let n: i64 = trimmed
                .parse()
                .map_err(|_| invalid(format!("expected a whole number, got {trimmed:?}")))?;
            Value::from(n)
        }
        ValueKind::String | ValueKind::Enum(_) | ValueKind::Duration | ValueKind::Size => {
            Value::String(trimmed.to_string())
        }
        ValueKind::StringList => {
            // An empty item between commas is a typo, not "nothing": the
            // exclusion keys refuse it instead of silently dropping it.
            if super::workspace::is_exclusion_key(key.path)
                && !trimmed.is_empty()
                && trimmed.split(',').any(|item| item.trim().is_empty())
            {
                return Err(invalid(format!(
                    "empty entry in {trimmed:?}; remove the extra comma"
                )));
            }
            Value::Array(
                split_list(trimmed)
                    .map(|s| Value::String(s.to_string()))
                    .collect(),
            )
        }
        ValueKind::IntList => Value::Array(
            split_list(trimmed)
                .map(|s| {
                    s.parse::<i64>()
                        .map(Value::from)
                        .map_err(|_| invalid(format!("{s:?} is not a whole number")))
                })
                .collect::<Result<_, _>>()?,
        ),
        ValueKind::StringMap => {
            let mut map = serde_json::Map::new();
            for pair in split_list(trimmed) {
                let (k, v) = pair
                    .split_once('=')
                    .ok_or_else(|| invalid(format!("expected key=value, got {pair:?}")))?;
                map.insert(k.trim().to_string(), Value::String(v.trim().to_string()));
            }
            Value::Object(map)
        }
        ValueKind::Object => {
            return Err(KeyError::ObjectNotSettable {
                path: key.path.to_string(),
            });
        }
    };
    validate_value(key, &value)?;
    if key.path == "workItems.source" {
        let source = value.as_str().unwrap_or_default();
        super::work_items::WorkItemSource::parse(source).map_err(|error| KeyError::Value {
            path: key.path.to_string(),
            reason: error.to_string(),
        })?;
    }
    if key.path == "workItems.github.repository" {
        let repository = value.as_str().unwrap_or_default();
        super::work_items::parse_github_repository_setting(repository).map_err(|error| {
            KeyError::Value {
                path: key.path.to_string(),
                reason: error.to_string(),
            }
        })?;
    }
    if key.path == "workItems.linear.teamId" {
        let team_id = value.as_str().unwrap_or_default();
        super::work_items::parse_linear_team_id(team_id).map_err(|error| KeyError::Value {
            path: key.path.to_string(),
            reason: error.to_string(),
        })?;
    }
    Ok(value)
}

fn split_list(raw: &str) -> impl Iterator<Item = &str> {
    raw.split(',').map(str::trim).filter(|s| !s.is_empty())
}

/// Validate a file-shaped JSON value for a row (type + bounds + enum set).
/// `null` is always accepted: it means "not set here".
pub fn validate_value(key: &ConfigKey, value: &Value) -> Result<(), KeyError> {
    let invalid = |reason: String| KeyError::Value {
        path: key.path.to_string(),
        reason,
    };
    let shown = if key.sensitive {
        "<hidden: sensitive value>".to_string()
    } else {
        value.to_string()
    };
    if value.is_null() {
        return Ok(());
    }
    if key.path.starts_with("agents.hostSettings.") {
        use super::host_settings::{HostCopyPolicy, HostExcludePath};
        if key.path.ends_with(".maxBytes") {
            let size = value
                .as_str()
                .ok_or_else(|| invalid("expected a size string".into()))?
                .parse::<super::units::Size>()
                .map_err(invalid)?;
            if !(HostCopyPolicy::MIN_BYTES..=HostCopyPolicy::MAX_BYTES).contains(&size.bytes()) {
                return Err(invalid("expected a size between 1KiB and 64GiB".into()));
            }
        }
        if key.path.ends_with(".exclude") {
            let paths: Vec<String> = serde_json::from_value(value.clone())
                .map_err(|_| invalid("expected a list of literal HOME-relative paths".into()))?;
            HostExcludePath::parse_list(&paths).map_err(|e| invalid(e.to_string()))?;
        }
    }
    // Project bindings are opaque typed JSON, never scalar override input.
    if key.path == "project.repos" {
        return serde_json::from_value::<Vec<crate::data::project::RepoBinding>>(value.clone())
            .map(|_| ())
            .map_err(|e| {
                invalid(format!(
                    "expected an ordered list of repository bindings: {e}"
                ))
            });
    }
    match key.kind {
        ValueKind::Bool => {
            if !value.is_boolean() {
                return Err(invalid(format!("expected true or false, got {shown}")));
            }
        }
        ValueKind::Int { min, max } => {
            let n = value
                .as_i64()
                .ok_or_else(|| invalid(format!("expected a whole number, got {shown}")))?;
            if min.is_some_and(|m| n < m) || max.is_some_and(|m| n > m) {
                return Err(invalid(format!(
                    "{n} is out of range ({})",
                    key.kind.describe()
                )));
            }
        }
        ValueKind::String => {
            if !value.is_string() {
                return Err(invalid(format!("expected a string, got {shown}")));
            }
            if key.path == "worktree.naming.prefix" {
                use crate::data::checkout_paths::{NamingPolicy, PartSeparator, PrefixSeparator};
                let prefix = value.as_str().unwrap();
                let checks = [
                    PrefixSeparator::Slash,
                    PrefixSeparator::Dot,
                    PrefixSeparator::Dash,
                    PrefixSeparator::Underscore,
                ]
                .map(|separator| NamingPolicy::new(prefix, separator, PartSeparator::Dash));
                if checks.iter().all(Result::is_err) {
                    return Err(invalid(checks[0].as_ref().unwrap_err().to_string()));
                }
            }
            if key.path == "skills.setupDir" {
                let path = value.as_str().unwrap();
                if path.is_empty()
                    || path.len() > 255
                    || path.as_bytes().get(1).is_some_and(|colon| {
                        *colon == b':' && path.as_bytes()[0].is_ascii_alphabetic()
                    })
                    || path.contains('\\')
                    || path.chars().any(char::is_control)
                    || !path.split('/').all(|part| !matches!(part, "" | "." | ".."))
                    || !std::path::Path::new(path)
                        .components()
                        .all(|part| matches!(part, std::path::Component::Normal(_)))
                {
                    return Err(invalid(
                        "expected a repository-relative folder such as .agents/skills".into(),
                    ));
                }
            }
            if key.path == "daemon.network.listeners.*.listen" {
                super::network::ListenAddr::parse(value.as_str().unwrap())
                    .map_err(|e| invalid(e.to_string()))?;
            }
        }
        ValueKind::Enum(values) => {
            let s = value.as_str().unwrap_or_default();
            if !values.contains(&s) {
                // Both spellings of the removed Docker Sandboxes runtime are
                // refused with the removal message, never a generic list.
                if key.path == "runtime.kind" && super::runtime::is_retired_runtime(s) {
                    return Err(KeyError::RetiredRuntime {
                        path: key.path.to_string(),
                        value: s.trim().to_string(),
                        env_var: None,
                    });
                }
                let hint = if key.path == "runtime.kind" {
                    super::runtime::RuntimeSelection::hint_for(s)
                        .map(|hint| format!("; {hint}"))
                        .unwrap_or_default()
                } else {
                    String::new()
                };
                return Err(invalid(format!(
                    "expected one of {}, got {shown}{hint}",
                    values.join(", ")
                )));
            }
        }
        ValueKind::Duration => {
            let s = value.as_str().ok_or_else(|| {
                invalid(format!(
                    "expected a duration string such as \"30s\", got {shown}"
                ))
            })?;
            s.parse::<super::units::DurationStr>().map_err(invalid)?;
        }
        ValueKind::Size => {
            let s = value.as_str().ok_or_else(|| {
                invalid(format!(
                    "expected a size string such as \"4GiB\", got {shown}"
                ))
            })?;
            s.parse::<super::units::Size>().map_err(invalid)?;
        }
        ValueKind::StringList => {
            let ok = value.as_array().is_some_and(|items| {
                items.iter().all(|item| {
                    let Some(s) = item.as_str() else { return false };
                    match key.path {
                        "daemon.network.listeners.*.tlsSans" => {
                            super::network::TlsSan::parse(s).is_ok()
                        }
                        "daemon.network.listeners.*.features" => {
                            ["squad", "worker", "engine"].contains(&s)
                        }
                        "workServers.*.allowEnv" => {
                            super::work_servers::validate_allow_env_entry(s).is_ok()
                        }
                        "workServers.*.allowSkills" => {
                            super::work_servers::validate_allow_skill_entry(s).is_ok()
                        }
                        "workspace.excludedDirs" | "workspace.excludedFiles" => {
                            super::workspace::WorkspaceRelativePath::parse(s).is_ok()
                        }
                        _ => true,
                    }
                })
            });
            if !ok {
                let expected = match key.path {
                    "daemon.network.listeners.*.tlsSans" => "a list of DNS names or IP literals",
                    "daemon.network.listeners.*.features" => {
                        "a list containing only squad, worker, or engine"
                    }
                    "workServers.*.allowEnv" => {
                        "a list of environment variable names matching ^[A-Z_][A-Z0-9_]*$"
                    }
                    "workServers.*.allowSkills" => {
                        "a list of skill names such as planner or library/planner"
                    }
                    "workspace.excludedDirs" | "workspace.excludedFiles" => {
                        "a list of literal mount-root-relative paths (no absolute paths, `..`, backslashes, `//`, globs, `:`, `,` or `.git`)"
                    }
                    _ => "a list of strings",
                };
                // Name the offending exclusion entry and why it is refused.
                let detail = value
                    .as_array()
                    .map(|items| {
                        items
                            .iter()
                            .filter_map(|item| item.as_str().map(str::to_owned))
                            .collect::<Vec<_>>()
                    })
                    .and_then(|items| super::workspace::validate_key_value(key.path, &items).err())
                    .map_or_else(String::new, |reason| format!("; {reason}"));
                return Err(invalid(format!("expected {expected}, got {shown}{detail}")));
            }
        }
        ValueKind::IntList => {
            let ok = value
                .as_array()
                .is_some_and(|a| a.iter().all(|v| v.as_i64().is_some()));
            if !ok {
                return Err(invalid(format!(
                    "expected a list of whole numbers, got {shown}"
                )));
            }
        }
        ValueKind::StringMap => {
            let ok = value
                .as_object()
                .is_some_and(|m| m.values().all(Value::is_string));
            if !ok {
                return Err(invalid(format!(
                    "expected an object of strings, got {shown}"
                )));
            }
        }
        ValueKind::Object => {
            if !value.is_object() {
                return Err(invalid(format!("expected an object, got {shown}")));
            }
        }
    }
    Ok(())
}

/// Walk a whole config file's JSON and check every key against the table:
/// unknown keys (with siblings and moved-to hints), map names, `-`/`_`
/// duplicates, value shapes and scope for `kind`.
pub fn validate_document(document: &Value, kind: FileKind) -> Result<(), KeyError> {
    let Some(object) = document.as_object() else {
        return Err(KeyError::Value {
            path: "(root)".into(),
            reason: format!("a config file must be a JSON object, got {document}"),
        });
    };
    if object.contains_key("project") && kind != FileKind::Project {
        return Err(KeyError::Scope {
            path: "project".into(),
            allowed: "a project config file",
            found: kind.as_str(),
        });
    }
    walk(object, "", "", kind)?;
    if let Some(daemon) = document.get("daemon") {
        let config: super::daemon::DaemonConfig =
            serde_json::from_value(daemon.clone()).map_err(|e| KeyError::Value {
                path: "daemon".into(),
                reason: e.to_string(),
            })?;
        super::network::validate_network_config(&config.network.unwrap_or_default()).map_err(
            |reason| KeyError::Value {
                path: "daemon.network.listeners".into(),
                reason,
            },
        )?;
    }
    Ok(())
}

fn walk(
    object: &serde_json::Map<String, Value>,
    concrete: &str,
    pattern: &str,
    kind: FileKind,
) -> Result<(), KeyError> {
    let star = join(pattern, "*");
    let star_row = CONFIG_KEYS.iter().find(|k| k.path == star);
    let is_map_level = pattern_is_branch(&star) || star_row.is_some();
    if is_map_level {
        let free_form = star_row.is_some_and(ConfigKey::free_form_names);
        let mut folded: BTreeMap<String, &str> = BTreeMap::new();
        for name in object.keys() {
            let path = join(concrete, name);
            if free_form {
                if name.is_empty() {
                    return Err(KeyError::Name {
                        path,
                        name: name.clone(),
                    });
                }
            } else {
                validate_map_member(pattern, &path, name)?;
                if let Some(previous) = folded.insert(fold_map_name(name), name) {
                    return Err(KeyError::DuplicateName {
                        a: join(concrete, previous),
                        b: path,
                    });
                }
            }
        }
    }
    for (name, value) in object {
        let path = join(concrete, name);
        let child = if is_map_level {
            star.clone()
        } else {
            join(pattern, name)
        };
        if let Some(key) = CONFIG_KEYS.iter().find(|k| k.path == child) {
            if !kind.admits(key.scope) {
                return Err(KeyError::Scope {
                    path,
                    allowed: key.scope.allowed_files(),
                    found: kind.as_str(),
                });
            }
            validate_value(key, value).map_err(|e| match e {
                KeyError::Value { reason, .. } => KeyError::Value {
                    path: path.clone(),
                    reason,
                },
                other => other,
            })?;
            if child == "workServers.*.labels.*" {
                let label = path.rsplit('.').next().unwrap_or_default();
                super::work_servers::validate_configured_label(label).map_err(|reason| {
                    KeyError::Value {
                        path: path.clone(),
                        reason,
                    }
                })?;
            }
            // Integration-owned options remain opaque, but the shared
            // `enabled` leaf must still be checked by its declared enum row.
            if child == "tui.integrations.*" {
                if let Some(enabled) = value.get("enabled") {
                    let enabled_key = CONFIG_KEYS
                        .iter()
                        .find(|candidate| candidate.path == "tui.integrations.*.enabled")
                        .expect("integration enabled key is in the key table");
                    validate_value(enabled_key, enabled).map_err(|e| match e {
                        KeyError::Value { reason, .. } => KeyError::Value {
                            path: join(&path, "enabled"),
                            reason,
                        },
                        other => other,
                    })?;
                }
            }
            continue;
        }
        if !pattern_is_branch(&child) {
            let mut error = KeyError::unknown(&path);
            if let KeyError::Unknown { moved, .. } = &mut error {
                *moved = moved_hint_for_value(&path, value);
            }
            return Err(error);
        }
        match value {
            Value::Null => {}
            Value::Object(inner) => walk(inner, &path, &child, kind)?,
            other => {
                // An old scalar key whose name is now a section (`runtime`).
                let hint = moved_hint(&path);
                return Err(KeyError::Value {
                    reason: format!("expected an object, got {other}{hint}"),
                    path,
                });
            }
        }
    }
    Ok(())
}

/// Check the map-name invariants (valid names, no two names that differ only
/// by `-` versus `_`) over a merged document. Layers are validated one file
/// at a time, so a collision between layers, or one introduced by an
/// override, is only visible here.
pub fn validate_map_names(document: &Value) -> Result<(), KeyError> {
    match document.as_object() {
        Some(object) => check_names(object, "", ""),
        None => Ok(()),
    }
}

fn check_names(
    object: &serde_json::Map<String, Value>,
    concrete: &str,
    pattern: &str,
) -> Result<(), KeyError> {
    let star = join(pattern, "*");
    let star_row = CONFIG_KEYS.iter().find(|k| k.path == star);
    let is_map_level = pattern_is_branch(&star) || star_row.is_some();
    if is_map_level && !star_row.is_some_and(ConfigKey::free_form_names) {
        let mut folded: BTreeMap<String, &str> = BTreeMap::new();
        for name in object.keys() {
            let path = join(concrete, name);
            validate_map_member(pattern, &path, name)?;
            if let Some(previous) = folded.insert(fold_map_name(name), name) {
                return Err(KeyError::DuplicateName {
                    a: join(concrete, previous),
                    b: path,
                });
            }
        }
    }
    for (name, value) in object {
        let child = if is_map_level {
            star.clone()
        } else {
            join(pattern, name)
        };
        if let Value::Object(inner) = value {
            if pattern_is_branch(&child) {
                check_names(inner, &join(concrete, name), &child)?;
            }
        }
    }
    Ok(())
}

/// The Markdown key table embedded in `docs/07-configuration.md` between
/// `<!-- key-table:start -->` and `<!-- key-table:end -->`.
pub fn render_docs_table() -> String {
    let mut out = String::from(
        "| Key | Type | Default | Scope | Sensitive | Live | Env | Meaning |\n\
         |---|---|---|---|---|---|---|---|\n",
    );
    for key in CONFIG_KEYS {
        // Metadata has no runtime/default/env override meaning. Its typed
        // project schema is documented separately from the settings table.
        if key.scope == KeyScope::ProjectMeta {
            continue;
        }
        let merge = if key.merge == Merge::Concat {
            " (additive)"
        } else {
            ""
        };
        // Provider definitions are refused from the environment (global config
        // file only), so no variable is advertised for them.
        let env = if key.has_env() && !key.path.starts_with("workItems.providers.") {
            format!("`{}`", key.env_pattern().replace('*', "<NAME>"))
        } else {
            "—".into()
        };
        out.push_str(&format!(
            "| `{}`{merge} | {} | `{}` | {} | {} | {} | {env} | {} |\n",
            key.path,
            key.kind.describe(),
            key.default,
            key.scope.as_str(),
            if key.sensitive { "yes" } else { "no" },
            if key.live { "yes" } else { "no" },
            key.doc,
        ));
    }
    out
}

/// Map members supplied by the built-in configuration even without a file.
pub fn builtin_member_names(prefix: &str) -> &'static [&'static str] {
    match prefix {
        "daemon.network.listeners" => &[super::network::DEFAULT_LISTENER],
        _ => &[],
    }
}

// ─── Editor shape policy (WI 0166) ──────────────────────────────────────────

/// How the settings editors (the TUI config dialog and the project editor)
/// present and edit a catalogue row.
///
/// [`key_shape`] is the **one** place this is decided. It derives the shape
/// from the row's value kind, merge behaviour and `*` segments; the explicit
/// exceptions are listed there and nowhere else.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum KeyShape {
    /// One leaf edited as one value. Replacing lists
    /// (`agents.yolo.disallowedTools`) are scalars too: the whole list is one
    /// value.
    Scalar,
    /// An additive (`Merge::Concat`) string list. Edited one entry at a
    /// time; written as a typed JSON array at the list key itself.
    List,
    /// A member of a user-named map of leaves (`agents.flags.*`). The map
    /// gets a header, and a new member may be added by name.
    MapMember,
    /// An opaque object leaf (`runtime.builtin.imageSource`): file-edited.
    Object,
    /// A member of a user-named map of opaque objects
    /// (`runtime.builtin.images.*`, `tui.integrations.*`). The map gets a
    /// file-edited header and no add-member action.
    ObjectMember,
    /// A leaf below a user-named object (`workServers.*.url`,
    /// `tui.integrations.*.enabled`): one scalar row per name that exists.
    /// It has no header; a new name is created by editing the file (or by
    /// `config set` with a full path).
    NestedLeaf,
    /// Shown by an enclosing row and never listed by itself.
    Hidden,
}

impl KeyShape {
    /// Whether rows of this shape are grouped under a synthetic header.
    pub fn has_header(self) -> bool {
        matches!(self, Self::List | Self::MapMember | Self::ObjectMember)
    }

    /// Whether a value of this shape can be written by an editor at all
    /// (objects are file-edited, hidden rows are edited through their
    /// enclosing row).
    pub fn is_inline_editable(self) -> bool {
        matches!(
            self,
            Self::Scalar | Self::List | Self::MapMember | Self::NestedLeaf
        )
    }
}

/// The editor shape of a catalogue row. See [`KeyShape`].
pub fn key_shape(key: &ConfigKey) -> KeyShape {
    // Explicit exception: the enclosing `workServers.*.labels` StringMap row
    // displays and edits these; the leaf row only types `config set`.
    if key.path == "workServers.*.labels.*" {
        return KeyShape::Hidden;
    }
    let stars = key.path.split('.').filter(|s| *s == "*").count();
    let names_last_segment = key.path.ends_with(".*");
    if key.kind == ValueKind::Object {
        return if names_last_segment {
            KeyShape::ObjectMember
        } else {
            KeyShape::Object
        };
    }
    if stars > 0 {
        return if names_last_segment && stars == 1 {
            KeyShape::MapMember
        } else {
            KeyShape::NestedLeaf
        };
    }
    if key.merge == Merge::Concat && key.kind == ValueKind::StringList {
        return KeyShape::List;
    }
    KeyShape::Scalar
}

/// A synthetic collection header (`agents.flags`, `runtime.builtin.images`,
/// `workflows.dynamic.guidance`) bound to the catalogue row that describes
/// it. A header is never a settable leaf: a map header resolves through its
/// **child** row (`agents.flags.*`), a list header through the list key
/// itself (its **parent** list row).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedHeader {
    /// The child row of a map, or the list row of a list.
    pub key: &'static ConfigKey,
    /// The header's concrete path, as given.
    pub path: String,
    /// `List`, `MapMember` or `ObjectMember`.
    pub shape: KeyShape,
    /// `Some("agents.flags.")` for a map of leaves or objects; `None` for a
    /// list (entries are positions, not keys).
    pub child_prefix: Option<String>,
}

impl ResolvedHeader {
    /// Whether a new member may be added by name (maps of leaves only).
    pub fn admits_new_member(&self) -> bool {
        self.shape == KeyShape::MapMember
    }

    /// Whether a new entry may be appended (additive lists only).
    pub fn admits_new_entry(&self) -> bool {
        self.shape == KeyShape::List
    }
}

/// The header path of a catalogue row: `agents.flags.*` → `agents.flags`,
/// a list row → itself. `None` for rows without a header.
pub fn header_path(key: &ConfigKey) -> Option<&'static str> {
    match key_shape(key) {
        KeyShape::List => Some(key.path),
        KeyShape::MapMember | KeyShape::ObjectMember => key.path.strip_suffix(".*"),
        _ => None,
    }
}

/// Nested agent override members have editable leaves, but adding a named
/// object requires the configuration file rather than the inline editor.
pub fn nested_file_header(key: &ConfigKey) -> Option<&'static str> {
    key.path
        .starts_with("agents.hostSettings.overrides.*.")
        .then_some("agents.hostSettings.overrides")
}

/// Resolve a concrete collection-header path. `None` when `path` is not a
/// header (an ordinary leaf, an unknown path, or a hidden family).
pub fn resolve_header(path: &str) -> Option<ResolvedHeader> {
    if let Some(key) = CONFIG_KEYS
        .iter()
        .find(|key| nested_file_header(key) == Some(path))
    {
        return Some(ResolvedHeader {
            key,
            path: path.to_string(),
            shape: KeyShape::ObjectMember,
            child_prefix: Some(format!("{path}.")),
        });
    }
    if let Ok(resolved) = resolve(path) {
        return (key_shape(resolved.key) == KeyShape::List).then(|| ResolvedHeader {
            key: resolved.key,
            path: path.to_string(),
            shape: KeyShape::List,
            child_prefix: None,
        });
    }
    let segments: Vec<&str> = path.split('.').collect();
    CONFIG_KEYS.iter().find_map(|key| {
        let shape = key_shape(key);
        if !matches!(shape, KeyShape::MapMember | KeyShape::ObjectMember) {
            return None;
        }
        let names = match_pattern(key.path.strip_suffix(".*")?, &segments)?;
        names
            .iter()
            .all(|name| is_valid_map_name(name))
            .then(|| ResolvedHeader {
                key,
                path: path.to_string(),
                shape,
                child_prefix: Some(format!("{path}.")),
            })
    })
}

/// Whether a project config file may hold this row as an ordinary setting
/// (`project.*` metadata is never an ordinary setting).
pub fn is_project_setting(key: &ConfigKey) -> bool {
    key.scope != KeyScope::ProjectMeta && FileKind::Project.admits(key.scope)
}

/// The outcome of checking a proposed map-member name.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MapMemberName {
    /// No layer or draft binds the name; `key` is the concrete key to set.
    New { key: String },
    /// The exact name is already bound; an editor focuses `key` for editing
    /// instead of replacing it.
    Existing { key: String },
}

impl MapMemberName {
    pub fn key(&self) -> &str {
        match self {
            Self::New { key } | Self::Existing { key } => key,
        }
    }
}

/// Check a proposed member `name` of the map whose header is `header`
/// (`agents.flags`), against the names already bound in any layer or draft.
///
/// The rules are the config schema's: the name must be accepted by
/// [`resolve`] for the concrete key (so [`MAP_NAME`], not an agent
/// allowlist: a custom agent that is not installed yet is a valid name), and
/// it may not collide with an existing name once `-`/`_` and case are folded
/// the way derived environment-variable names fold them.
pub fn check_map_member<S: AsRef<str>>(
    header: &str,
    name: &str,
    existing: &[S],
) -> Result<MapMemberName, KeyError> {
    let Some(resolved) = resolve_header(header) else {
        return Err(KeyError::unknown(header));
    };
    if !resolved.admits_new_member() {
        return Err(KeyError::ObjectNotSettable {
            path: header.to_string(),
        });
    }
    let invalid = || KeyError::Name {
        path: header.to_string(),
        name: name.to_string(),
    };
    // `resolve` splits on dots, so a name it would read as several segments
    // (or none) is refused here rather than resolving to some other key.
    if !is_valid_map_name(name) {
        return Err(invalid());
    }
    let key = format!("{header}.{name}");
    // CONFIG_KEYS is const, so separate resolutions can refer to distinct
    // allocations of the same catalogue row. Compare the row's value.
    match resolve(&key) {
        Ok(found) if found.key == resolved.key => {}
        Ok(_) => return Err(invalid()),
        Err(error) => return Err(error),
    }
    if existing.iter().any(|other| other.as_ref() == name) {
        return Ok(MapMemberName::Existing { key });
    }
    let folded = fold_map_name(name);
    if let Some(other) = existing
        .iter()
        .map(AsRef::as_ref)
        .find(|other| fold_map_name(other).eq_ignore_ascii_case(&folded))
    {
        return Err(KeyError::DuplicateName {
            a: format!("{header}.{other}"),
            b: key,
        });
    }
    Ok(MapMemberName::New { key })
}

// ─── Editor value encoding (WI 0166) ────────────────────────────────────────

/// A parsed editor input: a typed value to set, or the intent to remove the
/// override.
#[derive(Debug, Clone, PartialEq)]
pub enum ParsedEdit {
    Set(Value),
    Unset,
}

/// Parse text typed into a settings editor for `key`.
///
/// This is the **TUI edit encoding**, a superset of [`parse_input`] and not a
/// change to it: for a string-list key, input that starts with `[` is a JSON
/// array of strings, so one item may contain commas, spaces or quotes
/// (`["--add-dir", "a,b"]`). Anything else is parsed exactly like
/// `config set` (comma-separated lists, `null` to unset). Flag strings are
/// never shell-split.
pub fn parse_editor_input(key: &ConfigKey, raw: &str) -> Result<ParsedEdit, KeyError> {
    let trimmed = raw.trim();
    if key.kind == ValueKind::StringList && trimmed.starts_with('[') {
        let items: Vec<String> = serde_json::from_str(trimmed).map_err(|_| KeyError::Value {
            path: key.path.to_string(),
            reason: "expected a JSON array of strings such as [\"--flag\", \"a,b\"], or a \
                     comma-separated list"
                .into(),
        })?;
        return string_list_value(key, &items).map(ParsedEdit::Set);
    }
    Ok(match parse_input(key, raw)? {
        Value::Null => ParsedEdit::Unset,
        value => ParsedEdit::Set(value),
    })
}

/// The typed JSON array for a structured list edit of `key`, checked against
/// the row's type. Every item is kept verbatim: no trimming, no splitting,
/// and the literal text `null` stays text. Limits that depend on the merged
/// configuration (the effective guidance count) are checked when the whole
/// document is validated, not here.
pub fn string_list_value(key: &ConfigKey, items: &[String]) -> Result<Value, KeyError> {
    if key.kind != ValueKind::StringList {
        return Err(KeyError::Value {
            path: key.path.to_string(),
            reason: format!(
                "a list of strings cannot be stored in a {} setting",
                key.kind.describe()
            ),
        });
    }
    let value = Value::Array(items.iter().cloned().map(Value::String).collect());
    validate_value(key, &value)?;
    if key.path == "workflows.dynamic.guidance" {
        super::workflows::validate_guidance("workflows.dynamic", items).map_err(|error| {
            KeyError::Value {
                path: key.path.to_string(),
                reason: error.to_string(),
            }
        })?;
    }
    Ok(value)
}

/// The text an editor preloads to edit the whole typed `value` of `key`,
/// chosen so that [`parse_editor_input`] returns the same value: a string
/// list whose items all survive comma-splitting is shown comma-separated,
/// any other string list as a JSON array, and scalars as their plain text.
/// Sensitive values never reach this function (they are not carried as typed
/// values).
pub fn editor_text(key: &ConfigKey, value: &Value) -> String {
    match (key.kind, value) {
        (_, Value::String(s)) => s.clone(),
        (ValueKind::StringList, Value::Array(items)) => {
            let plain =
                |s: &str| !s.is_empty() && s == s.trim() && !s.contains(',') && !s.starts_with('[');
            let strings: Vec<&str> = items.iter().filter_map(Value::as_str).collect();
            let splittable = strings.len() == items.len()
                && !strings.is_empty()
                && strings != ["null"]
                && strings.iter().all(|s| plain(s));
            if splittable {
                strings.join(", ")
            } else {
                value.to_string()
            }
        }
        (ValueKind::IntList, Value::Array(items)) => items
            .iter()
            .map(Value::to_string)
            .collect::<Vec<_>>()
            .join(", "),
        (ValueKind::StringMap, Value::Object(map)) => map
            .iter()
            .map(|(k, v)| format!("{k}={}", v.as_str().unwrap_or_default()))
            .collect::<Vec<_>>()
            .join(","),
        (_, other) => other.to_string(),
    }
}

#[cfg(test)]
mod editor_contract_tests {
    use super::*;
    use serde_json::json;

    fn key(path: &str) -> &'static ConfigKey {
        CONFIG_KEYS.iter().find(|k| k.path == path).unwrap()
    }

    /// Every project-admissible catalogue row has exactly one editor shape,
    /// and every `*` family has an add route or is file-only, nested below an
    /// existing name, or hidden. Iterates the catalogue: no fixed count.
    #[test]
    fn every_project_admissible_family_has_a_shape_and_a_header_when_it_needs_one() {
        let mut families = 0;
        for row in CONFIG_KEYS {
            let shape = key_shape(row);
            // Shape follows type and merge metadata.
            assert_eq!(
                shape == KeyShape::List,
                row.merge == Merge::Concat,
                "{}: additive rows, and only they, are entry-edited lists",
                row.path
            );
            if row.merge == Merge::Concat {
                assert_eq!(row.kind, ValueKind::StringList, "{}", row.path);
            }
            assert_eq!(
                matches!(shape, KeyShape::Object | KeyShape::ObjectMember),
                row.kind == ValueKind::Object,
                "{}",
                row.path
            );
            assert_eq!(
                shape.is_inline_editable(),
                !matches!(
                    shape,
                    KeyShape::Object | KeyShape::ObjectMember | KeyShape::Hidden
                )
            );
            if !is_project_setting(row) {
                continue;
            }
            families += 1;
            match shape {
                KeyShape::Scalar | KeyShape::Object => {
                    assert!(!row.is_map_member(), "{}", row.path);
                    assert_eq!(header_path(row), None);
                    assert!(resolve_header(row.path).is_none(), "{}", row.path);
                }
                KeyShape::List => {
                    let header = resolve_header(row.path).unwrap();
                    assert_eq!(header.key, row);
                    assert!(header.admits_new_entry() && !header.admits_new_member());
                    assert_eq!(header.child_prefix, None);
                }
                KeyShape::MapMember | KeyShape::ObjectMember => {
                    let path = header_path(row).unwrap();
                    let header = resolve_header(path).unwrap();
                    assert_eq!(header.key, row, "{path}");
                    assert_eq!(header.shape, shape);
                    assert_eq!(header.child_prefix.as_deref(), Some(&*format!("{path}.")));
                    // The add route exists for maps of leaves and only them.
                    assert_eq!(header.admits_new_member(), shape == KeyShape::MapMember);
                    // A header is never a settable leaf.
                    assert!(resolve(path).is_err(), "{path} must not resolve as a key");
                }
                KeyShape::NestedLeaf => {
                    assert!(row.is_map_member(), "{}", row.path);
                    assert_eq!(header_path(row), None);
                }
                KeyShape::Hidden => panic!("{} is hidden but project-admissible", row.path),
            }
        }
        assert!(families > 0);
    }

    #[test]
    fn the_named_families_have_their_planned_shapes() {
        for (path, shape) in [
            ("workflows.dynamic.guidance", KeyShape::List),
            ("overlays", KeyShape::List),
            ("workflows.dynamic.agentsToModels.*", KeyShape::MapMember),
            ("agents.flags.*", KeyShape::MapMember),
            ("runtime.builtin.imageSource", KeyShape::Object),
            ("runtime.builtin.images.*", KeyShape::ObjectMember),
            ("runtime.builtin.registries.*", KeyShape::ObjectMember),
            ("tui.integrations.*", KeyShape::ObjectMember),
            ("tui.integrations.*.enabled", KeyShape::NestedLeaf),
            (
                "agents.hostSettings.overrides.*.exclude",
                KeyShape::NestedLeaf,
            ),
            ("agents.yolo.disallowedTools", KeyShape::Scalar),
            ("runtime.dockerfile", KeyShape::Scalar),
            ("workServers.*.labels", KeyShape::NestedLeaf),
            ("workServers.*.labels.*", KeyShape::Hidden),
        ] {
            assert_eq!(key_shape(key(path)), shape, "{path}");
        }
    }

    #[test]
    fn global_only_keys_and_project_metadata_are_not_project_settings() {
        for path in [
            "project.name",
            "project.repos",
            "project.setupSource",
            "runtime.kind",
            "workItems.providers.*.baseUrl",
            "workItems.providers.*.tokenEnv",
            "agents.auth.refresh.enabled",
            "daemon.maxConcurrentJobs",
            "workServers.*.url",
        ] {
            assert!(!is_project_setting(key(path)), "{path}");
        }
        for path in ["agents.flags.*", "workItems.dir", "tui.backend", "overlays"] {
            assert!(is_project_setting(key(path)), "{path}");
        }
    }

    #[test]
    fn headers_resolve_through_their_child_or_list_row_and_never_as_leaves() {
        let flags = resolve_header("agents.flags").unwrap();
        assert_eq!(flags.key.path, "agents.flags.*");
        assert_eq!(flags.child_prefix.as_deref(), Some("agents.flags."));
        let models = resolve_header("workflows.dynamic.agentsToModels").unwrap();
        assert_eq!(models.key.path, "workflows.dynamic.agentsToModels.*");
        assert!(models.admits_new_member());
        let guidance = resolve_header("workflows.dynamic.guidance").unwrap();
        assert_eq!(guidance.key.path, "workflows.dynamic.guidance");
        assert!(guidance.admits_new_entry());
        for object_map in [
            "runtime.builtin.images",
            "runtime.builtin.registries",
            "tui.integrations",
            "agents.hostSettings.overrides",
        ] {
            let header = resolve_header(object_map).unwrap();
            assert_eq!(header.shape, KeyShape::ObjectMember);
            assert!(!header.admits_new_member() && !header.admits_new_entry());
        }
        for not_a_header in [
            "agents",
            "agents.default",
            "agents.flags.codex",
            "runtime.builtin.imageSource",
            "workServers",
            "workServers.x.labels",
            "workflows.dynamic.guidance.0",
            "nope",
            "",
        ] {
            assert!(resolve_header(not_a_header).is_none(), "{not_a_header}");
        }
    }

    #[test]
    fn map_member_names_follow_the_schema_not_an_agent_allowlist() {
        let none: [&str; 0] = [];
        for header in ["agents.flags", "workflows.dynamic.agentsToModels"] {
            // A custom agent nobody installed, and an all-digit name.
            for name in ["my-custom_agent", "42", "a", &"a".repeat(63)] {
                assert_eq!(
                    check_map_member(header, name, &none).unwrap(),
                    MapMemberName::New {
                        key: format!("{header}.{name}")
                    }
                );
            }
            for name in [
                "",
                " ",
                "Codex",
                "-lead",
                "_lead",
                "a.b",
                "a b",
                "a/b",
                "a*",
                "é",
                &"a".repeat(64),
            ] {
                let error = check_map_member(header, name, &none).unwrap_err();
                assert!(matches!(error, KeyError::Name { .. }), "{name:?}: {error}");
                assert!(error.to_string().contains(MAP_NAME));
            }
        }
    }

    #[test]
    fn an_existing_name_is_focused_and_a_folded_collision_is_refused() {
        let existing = ["my-agent", "codex"];
        assert_eq!(
            check_map_member("agents.flags", "codex", &existing).unwrap(),
            MapMemberName::Existing {
                key: "agents.flags.codex".into()
            }
        );
        let error = check_map_member("agents.flags", "my_agent", &existing).unwrap_err();
        assert_eq!(
            error,
            KeyError::DuplicateName {
                a: "agents.flags.my-agent".into(),
                b: "agents.flags.my_agent".into(),
            }
        );
        // The same fold the derived environment names use.
        let row = key("agents.flags.*");
        assert_eq!(row.env_name(&["my-agent"]), row.env_name(&["my_agent"]));
        assert_eq!(
            check_map_member("agents.flags", "other", &existing)
                .unwrap()
                .key(),
            "agents.flags.other"
        );
    }

    #[test]
    fn only_maps_of_leaves_admit_a_new_member() {
        let none: [&str; 0] = [];
        for header in [
            "runtime.builtin.images",
            "runtime.builtin.registries",
            "tui.integrations",
            "workflows.dynamic.guidance",
        ] {
            assert!(matches!(
                check_map_member(header, "name", &none).unwrap_err(),
                KeyError::ObjectNotSettable { .. }
            ));
        }
        assert!(matches!(
            check_map_member("agents.default", "name", &none).unwrap_err(),
            KeyError::Unknown { .. }
        ));
    }

    #[test]
    fn the_json_array_form_keeps_argument_boundaries_and_the_comma_form_is_unchanged() {
        let flags = key("agents.flags.*");
        assert_eq!(
            parse_editor_input(flags, r#"["--add-dir", "a,b", "say \"hi\"", " lead"]"#).unwrap(),
            ParsedEdit::Set(json!(["--add-dir", "a,b", "say \"hi\"", " lead"]))
        );
        assert_eq!(
            parse_editor_input(flags, "--verbose, --model x").unwrap(),
            ParsedEdit::Set(json!(["--verbose", "--model x"]))
        );
        assert_eq!(
            parse_editor_input(flags, "--verbose, --model x").unwrap(),
            ParsedEdit::Set(parse_input(flags, "--verbose, --model x").unwrap())
        );
        assert_eq!(
            parse_editor_input(flags, "null").unwrap(),
            ParsedEdit::Unset
        );
        assert_eq!(
            parse_editor_input(flags, r#"["null"]"#).unwrap(),
            ParsedEdit::Set(json!(["null"]))
        );
        for malformed in [r#"["a""#, r#"["a", 1]"#, r#"[["a"]]"#, r#"[null]"#] {
            let error = parse_editor_input(flags, malformed)
                .unwrap_err()
                .to_string();
            assert!(
                error.contains("JSON array of strings"),
                "{malformed}: {error}"
            );
        }
        // Not a list key: `[` is ordinary text.
        assert_eq!(
            parse_editor_input(key("runtime.dockerfile"), "[x]").unwrap(),
            ParsedEdit::Set(json!("[x]"))
        );
        assert!(parse_editor_input(key("agents.launchMode"), "bogus").is_err());
    }

    #[test]
    fn editor_text_round_trips_whole_values() {
        let flags = key("agents.flags.*");
        for value in [
            json!(["--verbose", "--model x"]),
            json!(["a,b", "c"]),
            json!(["null"]),
            json!(["a", "null"]),
            json!([" padded "]),
            json!(["[bracket"]),
            json!([""]),
            json!([]),
            json!(["quote \" and \\ and \n and é"]),
        ] {
            let text = editor_text(flags, &value);
            assert_eq!(
                parse_editor_input(flags, &text).unwrap(),
                ParsedEdit::Set(value.clone()),
                "{value} via {text:?}"
            );
        }
        assert_eq!(
            editor_text(flags, &json!(["--verbose", "--model x"])),
            "--verbose, --model x"
        );
        let ports = key("runtime.builtin.network.hostPorts");
        for value in [json!([80, 443]), json!([])] {
            assert_eq!(
                parse_editor_input(ports, &editor_text(ports, &value)).unwrap(),
                ParsedEdit::Set(value)
            );
        }
        let vcpus = key("runtime.builtin.vcpus");
        assert_eq!(editor_text(vcpus, &json!(4)), "4");
        assert_eq!(editor_text(key("tui.worker.enabled"), &json!(true)), "true");
        assert_eq!(
            editor_text(key("runtime.dockerfile"), &json!("a, b")),
            "a, b"
        );
    }

    #[test]
    fn structured_list_values_keep_every_entry_verbatim() {
        let guidance = key("workflows.dynamic.guidance");
        let entries: Vec<String> = [
            "Plan first, then implement",
            "null",
            "quote \"this\" and \\that\\",
            "línea única — ünïcödé",
            "first line\nsecond line",
            "  leading space kept",
        ]
        .map(String::from)
        .to_vec();
        assert_eq!(
            string_list_value(guidance, &entries).unwrap(),
            json!(entries)
        );
        assert_eq!(
            string_list_value(key("overlays"), &["env(A,B)".to_string()]).unwrap(),
            json!(["env(A,B)"])
        );
        assert_eq!(string_list_value(guidance, &[]).unwrap(), json!([]));
        // The existing guidance rules, not new ones.
        for bad in [
            vec![" ".to_string()],
            vec!["x".repeat(crate::data::config::workflows::GUIDANCE_MAX_ENTRY_LEN + 1)],
            vec!["x".to_string(); crate::data::config::workflows::GUIDANCE_MAX_ENTRIES + 1],
        ] {
            let error = string_list_value(guidance, &bad).unwrap_err();
            assert!(matches!(error, KeyError::Value { .. }), "{error}");
        }
        assert!(string_list_value(key("agents.default"), &["x".to_string()]).is_err());
        assert!(string_list_value(
            key("runtime.builtin.network.hostPorts"),
            &["80".to_string()]
        )
        .is_err());
    }
}

#[cfg(test)]
mod skills_setup_tests {
    use super::*;
    #[test]
    fn setup_dir_accepts_only_normal_repository_relative_paths() {
        let key = CONFIG_KEYS
            .iter()
            .find(|key| key.path == "skills.setupDir")
            .unwrap();
        assert!(!key.has_env());
        for value in [".agents/skills", "custom/skills", ".pi/skills"] {
            validate_value(key, &serde_json::json!(value)).unwrap();
        }
        for value in [
            "",
            "/absolute",
            "../escape",
            "a/../b",
            "a/./b",
            "a//b",
            "a/",
            "a\\b",
            "a\nb",
        ] {
            let error = validate_value(key, &serde_json::json!(value))
                .unwrap_err()
                .to_string();
            assert!(error.contains("skills.setupDir"));
            assert!(error.contains("repository-relative folder"));
        }
        assert!(validate_value(key, &serde_json::json!("a".repeat(256))).is_err());
    }
}
