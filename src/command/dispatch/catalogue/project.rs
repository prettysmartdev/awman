//! `project` — named-project commands (WI 0045 §3a, §11.6).
//!
//! `project setup` prepares a project-owned setup folder: the base and agent
//! images built from it and, on request, the Dockerfile refresh agent. It
//! runs in a session that belongs to a project (a project tab in the TUI or
//! webapp).

use super::*;

pub(super) const PROJECT: CommandSpec = CommandSpec {
    name: "project",
    aliases: &[],
    help: "Manage named projects.",
    long_help: None,
    arguments: &[],
    flags: &[],
    api_availability: ApiAvailability::Disabled,
    build: crate::command::dispatch::build::unsupported,
    gateway_need: GatewayNeed::None,
    requires_container_tier: false,
    requires_runtime: true,
    opens_tui_when_bare: false,
    internal: false,
    relay_allowed: false,
    subcommands: &[
        &PROJECT_SETUP,
        &PROJECT_CREATE,
        &PROJECT_LIST,
        &PROJECT_SHOW,
        &PROJECT_EDIT,
        &PROJECT_APPROVE,
        &PROJECT_DELETE,
    ],
};

pub(super) const PROJECT_SETUP: CommandSpec = CommandSpec {
    name: "setup",
    aliases: &[],
    help:
        "Prepare the current project's own setup and images. Run it in a session of a project that \
           uses project-owned setup.",
    long_help: None,
    arguments: &[],
    flags: &[
        FlagSpec {
            long: "headless",
            short: None,
            help:
                "Use unattended setup answers and run an explicitly requested audit in print mode.",
            kind: FlagKind::Bool,
            default: FlagDefault::Bool(false),
            frontends: FrontendVisibility::All,
            conflicts_with: &[],
            implies: &[],
            optional: true,
        },
        FlagSpec {
            long: "audit",
            short: None,
            help: "Run the Dockerfile refresh agent over every bound repository, then rebuild the \
                   project images.",
            kind: FlagKind::Bool,
            default: FlagDefault::Bool(false),
            frontends: FrontendVisibility::All,
            conflicts_with: &["no-audit"],
            implies: &[],
            optional: true,
        },
        FlagSpec {
            long: "no-audit",
            short: None,
            help: "Do not run the Dockerfile refresh agent, and do not ask.",
            kind: FlagKind::Bool,
            default: FlagDefault::Bool(false),
            frontends: FrontendVisibility::All,
            conflicts_with: &["audit"],
            implies: &[],
            optional: true,
        },
        FlagSpec {
            long: "build",
            short: None,
            help: "Build the project base and agent images from the project folder.",
            kind: FlagKind::Bool,
            default: FlagDefault::Bool(false),
            frontends: FrontendVisibility::All,
            conflicts_with: &[],
            implies: &[],
            optional: true,
        },
        FlagSpec {
            long: "agent",
            short: None,
            help: "Agent to prepare and to run the refresh with; defaults to the configured agent.",
            kind: FlagKind::String,
            default: FlagDefault::None,
            frontends: FrontendVisibility::All,
            conflicts_with: &[],
            implies: &[],
            optional: true,
        },
    ],
    api_availability: ApiAvailability::Standard,
    build: crate::command::dispatch::build::project_setup,
    gateway_need: GatewayNeed::None,
    requires_container_tier: false,
    requires_runtime: true,
    opens_tui_when_bare: false,
    internal: false,
    relay_allowed: true,
    subcommands: &[],
};

// ─── WI 0118: owner-local project management ────────────────────────────────
//
// The leaves are owner-local: never offered through the API or a relay.
// Behavior is in `command::project::management`.

macro_rules! project_manage_leaf {
    ($ident:ident, $name:literal, $help:literal, $long:expr, $args:expr, $flags:expr) => {
        pub(super) const $ident: CommandSpec = CommandSpec {
            name: $name,
            aliases: &[],
            help: $help,
            long_help: $long,
            arguments: $args,
            flags: $flags,
            api_availability: ApiAvailability::Disabled,
            build: crate::command::dispatch::build::project_manage,
            gateway_need: GatewayNeed::None,
            requires_container_tier: false,
            requires_runtime: false,
            opens_tui_when_bare: false,
            internal: false,
            relay_allowed: false,
            subcommands: &[],
        };
    };
}

const fn manage_flag(long: &'static str, help: &'static str, kind: FlagKind) -> FlagSpec {
    FlagSpec {
        long,
        short: None,
        help,
        kind,
        default: match kind {
            FlagKind::Bool => FlagDefault::Bool(false),
            FlagKind::VecString => FlagDefault::EmptyVec,
            _ => FlagDefault::None,
        },
        frontends: FrontendVisibility::CliAndTui,
        conflicts_with: &[],
        implies: &[],
        optional: true,
    }
}

const PROJECT_ARGUMENT: ArgumentSpec = ArgumentSpec {
    name: "project",
    help: "Project name or ID.",
    kind: ArgumentKind::String,
    optional: false,
};

const MANAGE_JSON_FLAG: FlagSpec = manage_flag("json", "Print the result as JSON.", FlagKind::Bool);
const MANAGE_REVISION_FLAG: FlagSpec = manage_flag(
    "revision",
    "The project revision this change starts from (from `project show --json`). A stale \
     revision changes nothing. Defaults to the revision this command reads and shows.",
    FlagKind::String,
);
const MANAGE_YES_FLAG: FlagSpec = manage_flag(
    "yes",
    "Commit the change. Without it the command only shows what it would do.",
    FlagKind::Bool,
);
const SETUP_SOURCE_FLAG: FlagSpec = manage_flag(
    "setup-source",
    "Where ordinary setup comes from: primary-repo (the primary repository's .awman) or \
     project (the project's own folder).",
    FlagKind::Enum(&["primary-repo", "project"]),
);

project_manage_leaf!(
    PROJECT_CREATE,
    "create",
    "Create a named project.",
    Some(
        "Create a named project that binds one or more local repositories or working \
         directories. Each binding is checked and authorized now; nothing is created if any \
         check fails."
    ),
    &[ArgumentSpec {
        name: "name",
        help: "Display name of the project.",
        kind: ArgumentKind::String,
        optional: false,
    }],
    &[
        manage_flag(
            "repo",
            "Bind a Git repository: [SLUG=]PATH. Repeatable; the first is the default primary.",
            FlagKind::VecString,
        ),
        manage_flag(
            "directory",
            "Bind a plain directory (directory mount scope): [SLUG=]PATH. Repeatable.",
            FlagKind::VecString,
        ),
        manage_flag(
            "primary",
            "The default primary repository, by slug or path.",
            FlagKind::String,
        ),
        SETUP_SOURCE_FLAG,
        manage_flag(
            "default-agent",
            "Default agent for a project with project-owned setup.",
            FlagKind::String,
        ),
        MANAGE_JSON_FLAG,
    ]
);
project_manage_leaf!(
    PROJECT_LIST,
    "list",
    "List named projects.",
    None,
    &[],
    &[MANAGE_JSON_FLAG]
);
project_manage_leaf!(
    PROJECT_SHOW,
    "show",
    "Show a project's repositories, setup source and status.",
    Some(
        "Show a project's repositories with their mount scopes, the default primary, the setup \
         source, the status and the revision. For a project that changed outside awman it also \
         shows the binding review (`project approve` uses the same review)."
    ),
    &[PROJECT_ARGUMENT],
    &[MANAGE_JSON_FLAG]
);
project_manage_leaf!(
    PROJECT_EDIT,
    "edit",
    "Change a project's name, repositories, primary, setup source or settings.",
    Some(
        "Change a project in one save: every requested change is validated together, every \
         resulting binding is re-authorized, and the project file is written once or not at \
         all. Project settings use --config-set/--config-unset; `project.*` metadata is not a \
         setting. A project that changed outside awman must be approved first."
    ),
    &[PROJECT_ARGUMENT],
    &[
        manage_flag(
            "name",
            "Rename the project (its ID does not change).",
            FlagKind::String
        ),
        manage_flag(
            "add-repo",
            "Add a Git repository: [SLUG=]PATH. Repeatable.",
            FlagKind::VecString,
        ),
        manage_flag(
            "add-directory",
            "Add a plain directory (directory mount scope): [SLUG=]PATH. Repeatable.",
            FlagKind::VecString,
        ),
        manage_flag(
            "remove-repo",
            "Remove a repository by slug or ID. Its files are not touched. Repeatable.",
            FlagKind::VecString,
        ),
        manage_flag(
            "mount-scope",
            "Change a repository's mount scope: REPO=git-root|directory. Repeatable.",
            FlagKind::VecString,
        ),
        manage_flag(
            "primary",
            "The default primary repository, by slug or ID.",
            FlagKind::String,
        ),
        SETUP_SOURCE_FLAG,
        manage_flag(
            "config-set",
            "Set a project setting: KEY=VALUE (as `config set` parses it). Repeatable.",
            FlagKind::VecString,
        ),
        manage_flag(
            "config-unset",
            "Remove a project setting: KEY. Repeatable.",
            FlagKind::VecString,
        ),
        manage_flag(
            "dry-run",
            "Show the changes, affected repositories and any problems without saving.",
            FlagKind::Bool,
        ),
        MANAGE_REVISION_FLAG,
        MANAGE_JSON_FLAG,
    ]
);
project_manage_leaf!(
    PROJECT_APPROVE,
    "approve",
    "Review and approve a project's changed repositories or setup source.",
    Some(
        "Show what changed since the project was last approved — added, removed and moved \
         repositories, mount scopes, the primary and the setup source — and every current \
         repository. With --yes, re-check and authorize every repository and approve exactly \
         the reviewed revision."
    ),
    &[PROJECT_ARGUMENT],
    &[MANAGE_YES_FLAG, MANAGE_REVISION_FLAG, MANAGE_JSON_FLAG]
);
project_manage_leaf!(
    PROJECT_DELETE,
    "delete",
    "Delete a project's own folder. Its repositories are not touched.",
    Some(
        "Show the project folder that would be removed and the repositories that stay. With \
         --yes, remove the folder. Refused while a session, job or run of the project is \
         active."
    ),
    &[PROJECT_ARGUMENT],
    &[MANAGE_YES_FLAG, MANAGE_REVISION_FLAG, MANAGE_JSON_FLAG]
);
