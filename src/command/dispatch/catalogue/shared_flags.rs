//! Flag arrays more than one command declares, and the `const fn` machinery
//! that derives one array from another.
//!
//! Deriving rather than copying is what keeps `exec prompt` and `remote exec
//! prompt` from drifting from `chat`: a flag added to the base set appears in
//! all of them, and the compiler checks the arity.
//!
//! Split out of `dispatch/catalogue.rs` by WI 0114 F-51. The specs are data;
//! `ROOT` in `mod.rs` is what assembles them into the tree.

use super::*;

// ─── Programmatic derivation of remote exec flag sets ────────────────────────
//
// Per the work item: `remote exec workflow` accepts the same flags as the
// local `exec workflow`, minus flags that make no sense remotely (`--workdir`
// is implicit, `--worktree` is a local-session concern, and `--json` shapes the
// local outcome, which the server reports itself). Plus remote-transport
// flags (`--session`, `--follow`), with the target selected by global `--remote`. Every kept
// flag is forwarded to the server; an excluded one is an unknown flag, so it
// is refused rather than silently dropped.
//
// The flag list is built at compile time by const fn so that any future
// addition to AGENT_RUN_FLAGS_NO_WORKTREE / EXEC_WORKFLOW_FLAGS is picked up
// automatically — no manual list maintenance.

//
// WI 0070: `--settings-profile`, `--agent-session` and `--automation` select
// owner-local host state and guarded terminal control. They are excluded so a
// remote target can never be asked for a host profile by a flag in `args`.
pub(super) const REMOTE_EXEC_EXCLUDED_FLAG_NAMES: &[&str] = &[
    // WI 0118: `--project` selects an owner-local named project; a remote
    // target admits its own project (target-issued admission), never a flag.
    "project",
    "workdir",
    "worktree",
    "branch",
    "pr",
    "json",
    "settings-profile",
    "agent-session",
    "automation",
];

pub(super) const REMOTE_TRANSPORT_FLAGS: [FlagSpec; 2] = [
    FlagSpec {
        long: "session",
        short: None,
        help: "Session ID to use on the remote host.",
        kind: FlagKind::OptionalString,
        default: FlagDefault::None,
        frontends: FrontendVisibility::All,
        conflicts_with: &[],
        implies: &[],
        optional: true,
    },
    FlagSpec {
        long: "follow",
        short: Some('f'),
        help: "Stream logs via SSE until the command completes.",
        kind: FlagKind::Bool,
        default: FlagDefault::Bool(false),
        frontends: FrontendVisibility::All,
        conflicts_with: &[],
        implies: &[],
        optional: true,
    },
];

pub(super) const fn const_str_eq(a: &str, b: &str) -> bool {
    let a = a.as_bytes();
    let b = b.as_bytes();
    if a.len() != b.len() {
        return false;
    }
    let mut i = 0;
    while i < a.len() {
        if a[i] != b[i] {
            return false;
        }
        i += 1;
    }
    true
}

pub(super) const fn const_str_in_list(needle: &str, haystack: &[&str]) -> bool {
    let mut i = 0;
    while i < haystack.len() {
        if const_str_eq(haystack[i], needle) {
            return true;
        }
        i += 1;
    }
    false
}

pub(super) const fn count_kept(base: &[FlagSpec], excluded: &[&str]) -> usize {
    let mut count = 0;
    let mut i = 0;
    while i < base.len() {
        if !const_str_in_list(base[i].long, excluded) {
            count += 1;
        }
        i += 1;
    }
    count
}

pub(super) const REMOTE_EXEC_WORKFLOW_KEPT: usize =
    count_kept(&EXEC_WORKFLOW_FLAGS, REMOTE_EXEC_EXCLUDED_FLAG_NAMES);
pub(super) const REMOTE_EXEC_WORKFLOW_TOTAL: usize =
    REMOTE_TRANSPORT_FLAGS.len() + REMOTE_EXEC_WORKFLOW_KEPT;

pub(super) const REMOTE_EXEC_PROMPT_KEPT: usize =
    count_kept(&EXEC_PROMPT_FLAGS, REMOTE_EXEC_EXCLUDED_FLAG_NAMES);
pub(super) const REMOTE_EXEC_PROMPT_TOTAL: usize =
    REMOTE_TRANSPORT_FLAGS.len() + REMOTE_EXEC_PROMPT_KEPT;

pub(super) const fn build_remote_flags<const N: usize>(
    base: &[FlagSpec],
    excluded: &[&str],
) -> [FlagSpec; N] {
    let mut out: [FlagSpec; N] = [REMOTE_TRANSPORT_FLAGS[0]; N];
    let mut idx = 0;
    let mut i = 0;
    while i < REMOTE_TRANSPORT_FLAGS.len() {
        out[idx] = REMOTE_TRANSPORT_FLAGS[i];
        idx += 1;
        i += 1;
    }
    let mut j = 0;
    while j < base.len() {
        if !const_str_in_list(base[j].long, excluded) {
            out[idx] = base[j];
            // Local implications are applied by the receiving exec command.
            let mut k = 0;
            let mut excluded_count = 0;
            while k < base[j].implies.len() {
                if const_str_in_list(base[j].implies[k], excluded) {
                    excluded_count += 1;
                }
                k += 1;
            }
            if excluded_count > 0 {
                assert!(
                    excluded_count == base[j].implies.len(),
                    "mixed remote implications need an explicit projection"
                );
                out[idx].implies = &[];
            }
            idx += 1;
        }
        j += 1;
    }
    out
}

pub(super) const REMOTE_EXEC_WORKFLOW_FLAGS: [FlagSpec; REMOTE_EXEC_WORKFLOW_TOTAL] =
    build_remote_flags::<REMOTE_EXEC_WORKFLOW_TOTAL>(
        &EXEC_WORKFLOW_FLAGS,
        REMOTE_EXEC_EXCLUDED_FLAG_NAMES,
    );

pub(super) const REMOTE_EXEC_PROMPT_FLAGS: [FlagSpec; REMOTE_EXEC_PROMPT_TOTAL] =
    build_remote_flags::<REMOTE_EXEC_PROMPT_TOTAL>(
        &EXEC_PROMPT_FLAGS,
        REMOTE_EXEC_EXCLUDED_FLAG_NAMES,
    );

// ─── Reusable agent-run flag arrays ─────────────────────────────────────────

/// Shared agent-run flags for `chat` and `exec prompt` (without workflow-only
/// flags). Mode flags `yolo` / `auto` / `plan` are mutually exclusive.
pub(super) const AGENT_RUN_FLAGS_NO_WORKTREE: [FlagSpec; 9] = [
    FlagSpec {
        long: "headless",
        short: Some('n'),
        help: "Run the agent headless (print mode).",
        kind: FlagKind::Bool,
        default: FlagDefault::Bool(false),
        frontends: FrontendVisibility::All,
        conflicts_with: &[],
        implies: &[],
        optional: true,
    },
    FlagSpec {
        long: "plan",
        short: None,
        help: "Start the agent in its native plan (or read-only) mode. Does not change workspace mounts.",
        kind: FlagKind::Bool,
        default: FlagDefault::Bool(false),
        frontends: FrontendVisibility::All,
        conflicts_with: &["yolo", "auto"],
        implies: &[],
        optional: true,
    },
    FlagSpec {
        long: "allow-docker",
        short: None,
        help: "Mount the host Docker daemon socket into the agent container.",
        kind: FlagKind::Bool,
        default: FlagDefault::Bool(false),
        frontends: FrontendVisibility::All,
        conflicts_with: &[],
        implies: &[],
        optional: true,
    },
    FlagSpec {
        long: "yolo",
        short: None,
        help: "Enable fully autonomous mode.",
        kind: FlagKind::Bool,
        default: FlagDefault::Bool(false),
        frontends: FrontendVisibility::All,
        conflicts_with: &["plan"],
        implies: &[],
        optional: true,
    },
    FlagSpec {
        long: "auto",
        short: None,
        help: "Enable auto permission mode.",
        kind: FlagKind::Bool,
        default: FlagDefault::Bool(false),
        frontends: FrontendVisibility::All,
        conflicts_with: &["plan"],
        implies: &[],
        optional: true,
    },
    FlagSpec {
        long: "agent",
        short: None,
        help: "Agent to use (overrides .awman/config.json).",
        kind: FlagKind::OptionalString,
        default: FlagDefault::None,
        frontends: FrontendVisibility::All,
        conflicts_with: &[],
        implies: &[],
        optional: true,
    },
    FlagSpec {
        long: "model",
        short: None,
        help: "Override the model used by the launched agent.",
        kind: FlagKind::OptionalString,
        default: FlagDefault::None,
        frontends: FrontendVisibility::All,
        conflicts_with: &[],
        implies: &[],
        optional: true,
    },
    FlagSpec {
        long: "overlay",
        short: Some('o'),
        help:
            "Mount a directory or context(repo@<key>[:ro|rw]) into the agent container. Repeatable.",
        kind: FlagKind::VecString,
        default: FlagDefault::EmptyVec,
        frontends: FrontendVisibility::All,
        conflicts_with: &[],
        implies: &[],
        optional: true,
    },
    FlagSpec {
        long: "agent-flag",
        short: None,
        help: "Repeatable extra argument for the agent command, replacing its agents.flags \
               entry (pass as --agent-flag=--verbose).",
        kind: FlagKind::AgentArg,
        default: FlagDefault::EmptyVec,
        frontends: FrontendVisibility::All,
        conflicts_with: &[],
        implies: &[],
        optional: true,
    },
];

/// Selectors for choosing a persistent session worktree. These are limited to
/// local frontends because they can select a host directory to mount.
pub(super) const SESSION_WORKTREE_FLAGS: [FlagSpec; 3] = [
    FlagSpec {
        long: "branch",
        short: None,
        help: "Run in a worktree for this branch.",
        kind: FlagKind::OptionalString,
        default: FlagDefault::None,
        frontends: FrontendVisibility::CliAndTui,
        conflicts_with: &["pr", "worktree"],
        implies: &[],
        optional: true,
    },
    FlagSpec {
        long: "pr",
        short: None,
        help: "Run in a worktree for this GitHub pull request.",
        kind: FlagKind::OptionalString,
        default: FlagDefault::None,
        frontends: FrontendVisibility::CliAndTui,
        conflicts_with: &["branch", "worktree"],
        implies: &[],
        optional: true,
    },
    FlagSpec {
        long: "worktree",
        short: None,
        help: "Reuse an existing named or path-based Git worktree.",
        kind: FlagKind::OptionalString,
        default: FlagDefault::None,
        frontends: FrontendVisibility::CliAndTui,
        conflicts_with: &["branch", "pr"],
        implies: &[],
        optional: true,
    },
];

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SessionWorktreeTarget {
    Branch(String),
    PullRequest(String),
    Existing(String),
}

/// `--interactive`: run the agent in a PTY. It is already the CLI/TUI
/// default; it exists so a request to the daemon's worker (`POST
/// /v1/worker/commands`) can ask for a PTY over the push default of
/// `headless`, where `daemon.features.worker.push.allowOverride` permits (WI
/// 0141). Declared on `exec prompt` and `exec workflow` only (and so on their
/// `remote exec` forms). The conflict is declared on this side alone: `chat`
/// and `ready` share `--headless`'s spec and have no `--interactive`, and the
/// conflict is symmetric in both clap and the raw-args projection.
pub(super) const INTERACTIVE_FLAG: [FlagSpec; 1] = [FlagSpec {
    long: "interactive",
    short: None,
    help: "Run the agent interactively in a terminal (PTY). Overrides a daemon worker's \
           headless default where the worker allows it.",
    kind: FlagKind::Bool,
    default: FlagDefault::Bool(false),
    frontends: FrontendVisibility::All,
    conflicts_with: &["headless"],
    implies: &[],
    optional: true,
}];

/// `--read-only-workspace` (WI 0152) on `exec prompt` and `exec workflow`, and
/// so on their `remote exec` forms. Visible to every frontend: the API and
/// push commands pass it in `args`. Its conflict with `--dynamic` is checked by
/// `exec workflow` itself, because `exec prompt` has no `--dynamic` to name.
pub(super) const READ_ONLY_WORKSPACE_FLAG: [FlagSpec; 1] = [FlagSpec {
    long: crate::data::workspace::READ_ONLY_WORKSPACE_FLAG,
    short: None,
    help: "Mount the workspace read-only; the agent can write only to /awman/output, mounted contexts and /tmp.",
    kind: FlagKind::Bool,
    default: FlagDefault::Bool(false),
    frontends: FrontendVisibility::All,
    conflicts_with: &["allow-docker"],
    implies: &[],
    optional: true,
}];

/// `--project <name|id>` (WI 0118) on `chat`, `exec prompt`, `exec workflow`,
/// `ready` and `init`: run the command in that named project. A local-owner
/// CLI option; resolved by `command::project::selector` before pinning.
pub(super) const PROJECT_SELECTOR_FLAG_SPEC: [FlagSpec; 1] = [FlagSpec {
    long: crate::command::project::selector::PROJECT_SELECTOR_FLAG,
    short: None,
    help: "Run in this named project (name or ID), as a session opened in that project would. Local owner only; \
           an unknown or unapproved project is an error.",
    kind: FlagKind::String,
    default: FlagDefault::None,
    frontends: FrontendVisibility::CliOnly,
    conflicts_with: &[],
    implies: &[],
    optional: true,
}];

/// `--settings-profile <NAME>` (WI 0070) on `chat`, `exec prompt` and `exec
/// workflow`: a named, persistent, private provider settings/history store.
/// NAME is validated as a `SettingsProfileName` in Layer 2; it is a name,
/// never a path. Local-owner only, so it is excluded from the `remote exec`
/// forms.
pub(super) const SETTINGS_PROFILE_FLAG: [FlagSpec; 1] = [FlagSpec {
    long: crate::data::settings_profile::SETTINGS_PROFILE_FLAG,
    short: None,
    help: "Use a named private settings/history profile for the agent in this repository \
           ([a-z0-9][a-z0-9_-]{0,62}; a name, not a path).",
    kind: FlagKind::OptionalString,
    default: FlagDefault::None,
    frontends: FrontendVisibility::All,
    conflicts_with: &[],
    implies: &[],
    optional: true,
}];

/// `--agent-session <ID>` (WI 0070) on `chat` and `exec prompt`: the exact
/// agent-owned conversation id to resume in the selected profile. Not an
/// awman session id; there is no `--native-session`/`--resume` alias.
/// Requires `--settings-profile`, which the command checks.
pub(super) const AGENT_SESSION_FLAG: [FlagSpec; 1] = [FlagSpec {
    long: crate::data::settings_profile::AGENT_SESSION_FLAG,
    short: None,
    help: "Resume this exact agent-owned conversation id from the selected settings profile \
           (requires --settings-profile; not an awman session id).",
    kind: FlagKind::OptionalString,
    default: FlagDefault::None,
    frontends: FrontendVisibility::All,
    conflicts_with: &[],
    implies: &[],
    optional: true,
}];

/// `--automation[=auto|require_full]` (WI 0070) on `chat` and `exec prompt`.
/// A bare `--automation` means `auto`; an explicit value needs `=`. Requires
/// `--settings-profile`; implies no approval, headless, plan or mount policy.
pub(super) const AUTOMATION_FLAG: [FlagSpec; 1] = [FlagSpec {
    long: crate::data::automation::AUTOMATION_FLAG,
    short: None,
    help: "Own the agent's turn lifecycle and report status assurance: --automation (auto) \
           or --automation=require_full (requires --settings-profile).",
    kind: FlagKind::OptionalEnum {
        values: crate::data::automation::AutomationMode::VALUES,
        missing: crate::data::automation::AutomationMode::MISSING_VALUE,
    },
    default: FlagDefault::None,
    frontends: FrontendVisibility::All,
    conflicts_with: &[],
    implies: &[],
    optional: true,
}];

/// Help for `--work-item`: every reference form the resolver accepts, so the
/// grammar is described once for `exec prompt`, `exec workflow` and `new spec`.
pub(super) const WORK_ITEM_HELP: &str =
    "Work item to use. A bare value (42, 0042, WI-42, ENG-123, PROJ-123) is looked up in \
     the configured workItems.source. Explicit forms ignore that setting: \
     local:<N>, a path to a local .md file, github:<N> or #<N> (issue on origin), \
     owner/repo#<N>, a GitHub issue URL, linear:<TEAM>-<N>, linear:<issue-uuid>, \
     https://linear.app/<workspace>/issue/<TEAM>-<N>, http:<provider>:<id>, or a URL under a \
     configured workItems.providers baseUrl. In a named-project workflow, unscoped values +     search all project sources; use repo:<slug>:<reference> or project:<reference> to select one source.";

/// `--work-item` (WI 0147), the one flag that names a work item on every
/// command that takes one. It replaced `--issue`, whose bare value meant a
/// GitHub issue; see `REPLACED_FLAGS` in `mod.rs`. A remote command forwards
/// the value as written, so the server resolves it against its own config.
pub(super) const WORK_ITEM_FLAG: [FlagSpec; 1] = [FlagSpec {
    long: "work-item",
    short: Some('w'),
    help: WORK_ITEM_HELP,
    kind: FlagKind::OptionalString,
    default: FlagDefault::None,
    frontends: FrontendVisibility::All,
    conflicts_with: &[],
    implies: &[],
    optional: true,
}];
/// Agent-run flags for `exec prompt` — common flags plus `--work-item` and
/// persistent session-worktree selectors.
///
/// Derived rather than copied (WI 0114 F-51): the base flags were written
/// out a second time here, so a change to one of them silently applied to
/// `chat` and not to `exec prompt`. The arity is checked by the compiler.
pub(super) const CHAT_FLAGS: [FlagSpec;
    AGENT_RUN_FLAGS_NO_WORKTREE.len()
        + SESSION_WORKTREE_FLAGS.len()
        + READ_ONLY_WORKSPACE_FLAG.len()
        + SETTINGS_PROFILE_FLAG.len()
        + AGENT_SESSION_FLAG.len()
        + AUTOMATION_FLAG.len()
        + PROJECT_SELECTOR_FLAG_SPEC.len()] = concat_flags(&[
    &AGENT_RUN_FLAGS_NO_WORKTREE,
    &SESSION_WORKTREE_FLAGS,
    &READ_ONLY_WORKSPACE_FLAG,
    &SETTINGS_PROFILE_FLAG,
    &AGENT_SESSION_FLAG,
    &AUTOMATION_FLAG,
    &PROJECT_SELECTOR_FLAG_SPEC,
]);

pub(super) const EXEC_PROMPT_FLAGS: [FlagSpec;
    AGENT_RUN_FLAGS_NO_WORKTREE.len()
        + WORK_ITEM_FLAG.len()
        + INTERACTIVE_FLAG.len()
        + SESSION_WORKTREE_FLAGS.len()
        + READ_ONLY_WORKSPACE_FLAG.len()
        + SETTINGS_PROFILE_FLAG.len()
        + AGENT_SESSION_FLAG.len()
        + AUTOMATION_FLAG.len()
        + PREREQUISITE_IDENTITY_FLAG.len()
        + PROJECT_SELECTOR_FLAG_SPEC.len()] = concat_flags(&[
    &AGENT_RUN_FLAGS_NO_WORKTREE,
    &WORK_ITEM_FLAG,
    &INTERACTIVE_FLAG,
    &SESSION_WORKTREE_FLAGS,
    &READ_ONLY_WORKSPACE_FLAG,
    &SETTINGS_PROFILE_FLAG,
    &AGENT_SESSION_FLAG,
    &AUTOMATION_FLAG,
    &PREREQUISITE_IDENTITY_FLAG,
    &PROJECT_SELECTOR_FLAG_SPEC,
]);

/// `--work-item`, which `exec workflow` lists before everything else.
pub(super) const EXEC_WORKFLOW_LEADING_FLAGS: [FlagSpec; 1] = WORK_ITEM_FLAG;

/// `--worktree`, which `exec workflow` lists between `--allow-docker` and
/// `--yolo` — the position the flag has always had in `--help`.
pub(super) const EXEC_WORKFLOW_WORKTREE_FLAG: [FlagSpec; 1] = [FlagSpec {
    long: "worktree",
    short: None,
    help: "Run in an isolated Git worktree under ~/.awman/worktrees/.",
    kind: FlagKind::Bool,
    default: FlagDefault::Bool(false),
    frontends: FrontendVisibility::All,
    conflicts_with: &[],
    implies: &[],
    optional: true,
}];

/// The flags `exec workflow` adds after the base set.
pub(super) const EXEC_WORKFLOW_TRAILING_FLAGS: [FlagSpec; 5] = [
    FlagSpec {
        long: "dynamic",
        short: None,
        help: "Have a leader agent design and run a workflow for --work-item. \
               Implies --yolo, --worktree, and context(workflow); the positional \
               workflow path must be omitted.",
        kind: FlagKind::Bool,
        default: FlagDefault::Bool(false),
        frontends: FrontendVisibility::All,
        // Mutual exclusions (positional path, --plan) and the --work-item
        // requirement are enforced in the command layer because --yolo may be
        // implied rather than explicitly supplied (WI-0092 §3).
        conflicts_with: &[],
        implies: &[],
        optional: true,
    },
    FlagSpec {
        long: "leader",
        short: None,
        help: "Agent and model for the dynamic leader, as agent::model \
               (e.g. claude::claude-opus-4-8). Only valid with --dynamic.",
        kind: FlagKind::OptionalString,
        default: FlagDefault::None,
        frontends: FrontendVisibility::All,
        conflicts_with: &[],
        implies: &[],
        optional: true,
    },
    FlagSpec {
        long: "on-dirty-merge-target",
        short: None,
        help: "What to do when the merge target has uncommitted changes before a worktree branch is merged back.",
        kind: FlagKind::Enum(&["ask", "commit", "stash", "fail"]),
        default: FlagDefault::None,
        frontends: FrontendVisibility::All,
        conflicts_with: &[],
        implies: &[],
        optional: true,
    },
    FlagSpec {
        long: "on-merge-failure",
        short: None,
        help: "What to do when merging a worktree branch back fails: ask, launch a fix agent, or keep the worktree.",
        kind: FlagKind::Enum(&["ask", "agent", "keep"]),
        default: FlagDefault::None,
        frontends: FrontendVisibility::All,
        conflicts_with: &[],
        implies: &[],
        optional: true,
    },
    FlagSpec {
        long: "on-existing-worktree",
        short: None,
        help: "What to do when the worktree for this run already exists: ask, resume it, recreate it (deletes the worktree, its branch and that branch's commits), or fail.",
        kind: FlagKind::Enum(&["ask", "resume", "recreate", "fail"]),
        default: FlagDefault::None,
        frontends: FrontendVisibility::All,
        conflicts_with: &[],
        implies: &[],
        optional: true,
    },
];

/// `--prerequisite-identity`, shared by the grant flags below and `exec prompt`,
/// which accepts only this one (a prompt has no SSH or token prerequisites).
pub(super) const PREREQUISITE_IDENTITY_FLAG: [FlagSpec; 1] = [FlagSpec {
    long: "prerequisite-identity",
    short: None,
    help: "Git identity for commit_changes and every agent container: host (your global \
           git identity), \"Name <email>\", or deny. Never granted by --yes.",
    kind: FlagKind::OptionalString,
    default: FlagDefault::None,
    frontends: FrontendVisibility::All,
    conflicts_with: &[],
    implies: &[],
    optional: true,
}];

/// The workflow prerequisite grant flags (WI 0149), shared by `exec workflow`
/// and `squad add` / `squad edit`.
///
/// A value is an explicit grant or denial, so the matching question is not
/// asked, on a TTY too. `--yes` never grants a credential. Visible to every
/// frontend so the same flags parse identically from CLI args, the TUI
/// command box and API `args`; an API or squad-daemon client is refused a
/// value that grants beyond the server's global policy.
pub(super) const PREREQUISITE_GRANT_FLAGS: [FlagSpec; 4] = [
    PREREQUISITE_IDENTITY_FLAG[0],
    FlagSpec {
        long: "prerequisite-ssh",
        short: None,
        help: "SSH key for push_branch: a key path under ~/.ssh (mounted read-only), \
               all (the whole ~/.ssh), or deny. Never granted by --yes.",
        kind: FlagKind::OptionalString,
        default: FlagDefault::None,
        frontends: FrontendVisibility::All,
        conflicts_with: &[],
        implies: &[],
        optional: true,
    },
    FlagSpec {
        long: "prerequisite-token",
        short: None,
        help: "GitHub token for create_pull_request, an HTTPS push_branch and poll_ci: \
               env:NAME, acquire (the configured token command), or deny. Never granted by --yes.",
        kind: FlagKind::OptionalString,
        default: FlagDefault::None,
        frontends: FrontendVisibility::All,
        conflicts_with: &[],
        implies: &[],
        optional: true,
    },
    FlagSpec {
        long: "prerequisite-unresolved",
        short: None,
        help: "What an unsatisfied workflow prerequisite does: warn and continue, or fail \
               before any container starts.",
        kind: FlagKind::Enum(&["warn", "fail"]),
        default: FlagDefault::None,
        frontends: FrontendVisibility::All,
        conflicts_with: &[],
        implies: &[],
        optional: true,
    },
];

/// `exec workflow --check-prerequisites` (WI 0149).
pub(super) const CHECK_PREREQUISITES_FLAG: [FlagSpec; 1] = [FlagSpec {
    long: "check-prerequisites",
    short: None,
    help: "Run only the workflow prerequisite checks, print the report and exit 0 when \
           all checks are satisfied or 1 when any check is missing, needs consent or is unknown.",
    kind: FlagKind::Bool,
    default: FlagDefault::Bool(false),
    frontends: FrontendVisibility::All,
    conflicts_with: &[],
    implies: &[],
    optional: true,
}];

/// Agent-run flags for `exec workflow`.
///
/// Derived rather than copied (WI 0114 F-51). Unlike `exec prompt` this is not
/// a plain append: `--work-item` comes first and `--worktree` sits inside the
/// base run, so the base set is spliced rather than concatenated. The order is
/// exactly what the literal had, because it is the order `--help` and the
/// generated command reference print.
pub(super) const EXEC_WORKFLOW_FLAGS: [FlagSpec; 26] = concat_flags(&[
    &EXEC_WORKFLOW_LEADING_FLAGS,
    AGENT_RUN_BEFORE_WORKTREE,
    &INTERACTIVE_FLAG,
    &EXEC_WORKFLOW_WORKTREE_FLAG,
    AGENT_RUN_AFTER_WORKTREE,
    &EXEC_WORKFLOW_TRAILING_FLAGS,
    &PREREQUISITE_GRANT_FLAGS,
    &CHECK_PREREQUISITES_FLAG,
    &[FlagSpec {
        long: "json",
        short: None,
        help: "Print the workflow outcome and prerequisite report as JSON.",
        kind: FlagKind::Bool,
        default: FlagDefault::Bool(false),
        frontends: FrontendVisibility::All,
        conflicts_with: &[],
        implies: &["headless"],
        optional: true,
    }],
    &READ_ONLY_WORKSPACE_FLAG,
    &SETTINGS_PROFILE_FLAG,
    &PROJECT_SELECTOR_FLAG_SPEC,
]);

/// The three base flags `exec workflow` declares differently.
///
/// `--yolo` and `--auto` imply `--worktree` here and say so in their help;
/// `--agent`'s help is shorter. Everything else in the base set is shared
/// verbatim, which is the point of deriving it (WI 0114 F-51): before, all
/// nine were written out again and only these three were meant to differ.
pub(super) const EXEC_WORKFLOW_BASE_OVERRIDES: [FlagSpec; 3] = [
    FlagSpec {
        long: "agent",
        short: None,
        help: "Agent to use.",
        kind: FlagKind::OptionalString,
        default: FlagDefault::None,
        frontends: FrontendVisibility::All,
        conflicts_with: &[],
        implies: &[],
        optional: true,
    },
    FlagSpec {
        long: "yolo",
        short: None,
        help: "Enable fully autonomous mode. Implies --worktree.",
        kind: FlagKind::Bool,
        default: FlagDefault::Bool(false),
        frontends: FrontendVisibility::All,
        conflicts_with: &["plan"],
        implies: &["worktree"],
        optional: true,
    },
    FlagSpec {
        long: "auto",
        short: None,
        help: "Enable auto permission mode. Implies --worktree.",
        kind: FlagKind::Bool,
        default: FlagDefault::Bool(false),
        frontends: FrontendVisibility::All,
        conflicts_with: &["plan"],
        implies: &["worktree"],
        optional: true,
    },
];

/// The base agent-run set as `exec workflow` declares it.
pub(super) const EXEC_WORKFLOW_BASE: [FlagSpec; AGENT_RUN_FLAGS_NO_WORKTREE.len()] =
    override_flags(&AGENT_RUN_FLAGS_NO_WORKTREE, &EXEC_WORKFLOW_BASE_OVERRIDES);

/// The base agent-run flags that precede `--worktree` in `exec workflow`:
/// `--headless`, `--plan`, `--allow-docker`.
const AGENT_RUN_BEFORE_WORKTREE: &[FlagSpec] = EXEC_WORKFLOW_BASE.split_at(3).0;
/// The rest of them: `--yolo`, `--auto`, `--agent`, `--model`, `--overlay`,
/// `--agent-flag`.
const AGENT_RUN_AFTER_WORKTREE: &[FlagSpec] = EXEC_WORKFLOW_BASE.split_at(3).1;

/// Concatenate flag arrays in order.
///
/// The `const fn` counterpart of `[a, b].concat()`, which is not available in
/// a `const` item. `N` must equal the total length; the compiler checks it.
/// Same technique as [`build_remote_flags`] above (WI 0114 F-51).
pub(super) const fn concat_flags<const N: usize>(parts: &[&[FlagSpec]]) -> [FlagSpec; N] {
    // Any `FlagSpec` will do as the fill value: every slot is overwritten
    // below, and the compiler rejects an `N` that leaves one behind.
    let mut out: [FlagSpec; N] = [REMOTE_TRANSPORT_FLAGS[0]; N];
    let mut written = 0;
    let mut p = 0;
    while p < parts.len() {
        let part = parts[p];
        let mut i = 0;
        while i < part.len() {
            out[written] = part[i];
            written += 1;
            i += 1;
        }
        p += 1;
    }
    out
}

/// `base`, with any flag whose `long` name appears in `overrides` replaced by
/// that override. Order follows `base`.
///
/// The `const fn` way to say "the same set, but these three are different"
/// (WI 0114 F-51). An override naming a flag that is not in `base` is a
/// mistake, and `every_override_replaces_a_base_flag` catches it.
pub(super) const fn override_flags<const N: usize>(
    base: &[FlagSpec],
    overrides: &[FlagSpec],
) -> [FlagSpec; N] {
    let mut out: [FlagSpec; N] = [REMOTE_TRANSPORT_FLAGS[0]; N];
    let mut i = 0;
    while i < base.len() {
        let mut chosen = base[i];
        let mut j = 0;
        while j < overrides.len() {
            if const_str_eq(overrides[j].long, base[i].long) {
                chosen = overrides[j];
            }
            j += 1;
        }
        out[i] = chosen;
        i += 1;
    }
    out
}

#[cfg(test)]
mod read_only_workspace_flag_tests {
    use super::*;
    use crate::data::workspace::READ_ONLY_WORKSPACE_FLAG as FLAG;

    const PATHS: [&[&str]; 4] = [
        &["exec", "prompt"],
        &["exec", "workflow"],
        &["remote", "exec", "prompt"],
        &["remote", "exec", "workflow"],
    ];

    fn args(list: &[&str]) -> Vec<String> {
        list.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn flag_is_declared_on_both_exec_leaves_and_their_remote_forms_for_every_frontend() {
        let catalogue = CommandCatalogue::get();
        for path in PATHS {
            let spec = catalogue.lookup(path).unwrap_or_else(|| panic!("{path:?}"));
            let flag = spec.find_flag(FLAG).unwrap_or_else(|| panic!("{path:?}"));
            assert!(matches!(flag.kind, FlagKind::Bool));
            assert_eq!(flag.frontends, FrontendVisibility::All);
            assert_eq!(flag.conflicts_with, &["allow-docker"]);
        }
        assert!(catalogue
            .lookup(&["exec", "prompt"])
            .unwrap()
            .api_availability
            .is_standard());
        assert!(catalogue
            .lookup(&["exec", "workflow"])
            .unwrap()
            .api_availability
            .is_standard());
        // WI 0070: `chat` declares the same spec, independent of `--plan`.
        let chat = catalogue.lookup(&["chat"]).unwrap();
        let flag = chat.find_flag(FLAG).expect("chat --read-only-workspace");
        assert!(matches!(flag.kind, FlagKind::Bool));
        assert_eq!(flag.conflicts_with, &["allow-docker"]);
        assert!(flag.implies.is_empty());
    }

    #[test]
    fn raw_args_parse_the_flag_and_refuse_it_with_allow_docker() {
        let catalogue = CommandCatalogue::get();
        for path in [&["exec", "prompt"][..], &["exec", "workflow"][..]] {
            let parsed = catalogue
                .parse_raw_args(path, &args(&["--read-only-workspace"]))
                .unwrap();
            assert_eq!(parsed.flag_bool(FLAG), Some(true), "{path:?}");
            let absent = catalogue.parse_raw_args(path, &args(&[])).unwrap();
            assert_ne!(absent.flag_bool(FLAG), Some(true), "{path:?}");
            let err = catalogue
                .parse_raw_args(path, &args(&["--read-only-workspace", "--allow-docker"]))
                .unwrap_err();
            // The raw-args projection reports a declared conflict as an
            // invalid value of the declaring flag.
            assert!(
                matches!(
                    &err,
                    crate::command::error::CommandError::InvalidFlagValue { flag, .. }
                        if flag == FLAG
                ) || matches!(
                    err,
                    crate::command::error::CommandError::MutuallyExclusive { .. }
                ),
                "{path:?}: {err:?}"
            );
        }
    }

    #[test]
    fn clap_parses_the_flag_and_refuses_it_with_allow_docker() {
        let cli = CommandCatalogue::get().build_clap_command();
        let matches = cli
            .clone()
            .try_get_matches_from(["awman", "exec", "prompt", "--read-only-workspace", "review"])
            .unwrap();
        let (_, exec) = matches.subcommand().unwrap();
        let (_, prompt) = exec.subcommand().unwrap();
        assert!(prompt.get_flag(FLAG));
        assert!(cli
            .try_get_matches_from([
                "awman",
                "exec",
                "workflow",
                "--read-only-workspace",
                "--allow-docker",
                "wf.toml",
            ])
            .is_err());
    }
}
