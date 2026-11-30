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
    subcommands: &[&PROJECT_SETUP],
};

pub(super) const PROJECT_SETUP: CommandSpec = CommandSpec {
    name: "setup",
    aliases: &[],
    help: "Prepare the current project's own setup and images. Run it in a tab of a project that \
           uses project-owned setup.",
    long_help: None,
    arguments: &[],
    flags: &[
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
