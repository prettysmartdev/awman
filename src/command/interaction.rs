//! Interaction resolution (WI 0141): how an agent runs — in a PTY
//! (`interactive`) or piped (`headless`) — is a setting of each daemon
//! feature, overridable per command or work item where the feature allows.
//!
//! The worker push admission path and pull worker call [`resolve_interaction`];
//! frontends build the `AgentIo` the decision asks for. Engine and Squad are
//! always interactive.

use crate::data::config::daemon::{DaemonSettings, Interaction};

/// Error code for a refused override (`400` on the API).
pub const INTERACTION_OVERRIDE_REFUSED: &str = "interaction_override_refused";

/// Which feature setting governs a run.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum InteractionSlot {
    /// `daemon.features.worker.push.interaction` (default `headless`).
    WorkerPush,
    /// `daemon.features.worker.pull.interaction` (default `interactive`).
    WorkerPull,
}

impl InteractionSlot {
    /// The config key path, for messages.
    pub fn key(self) -> &'static str {
        match self {
            Self::WorkerPush => "daemon.features.worker.push.interaction",
            Self::WorkerPull => "daemon.features.worker.pull.interaction",
        }
    }

    /// The configured default and whether overrides are allowed.
    pub fn configured(self, settings: &DaemonSettings) -> (Interaction, bool) {
        match self {
            Self::WorkerPush => (
                settings.worker.push_interaction,
                settings.worker.push_allow_override,
            ),
            Self::WorkerPull => (
                settings.worker.pull_interaction,
                settings.worker.pull_allow_override,
            ),
        }
    }
}

/// What a run gets.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InteractionDecision {
    pub interaction: Interaction,
    /// `Some((cols, rows))` from `daemon.terminal.{cols,rows}` for an
    /// interactive unattended run, so the daemon frontend sets
    /// `AgentIo::initial_size` and the runtime takes the PTY path. `None`
    /// for headless.
    pub pty_size: Option<(u16, u16)>,
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum InteractionRefused {
    /// The request asked for a mode other than the configured one while the
    /// feature's `allowOverride` is `false`.
    #[error("{key} is {} and overrides are disabled", configured.as_str())]
    OverrideDisabled {
        key: &'static str,
        configured: Interaction,
        requested: Interaction,
    },
}

impl InteractionRefused {
    pub fn code(&self) -> &'static str {
        INTERACTION_OVERRIDE_REFUSED
    }

    /// The setting that refused, e.g. `daemon.features.worker.push.interaction`.
    pub fn key(&self) -> &'static str {
        match self {
            Self::OverrideDisabled { key, .. } => key,
        }
    }

    pub fn configured(&self) -> Interaction {
        match self {
            Self::OverrideDisabled { configured, .. } => *configured,
        }
    }

    pub fn requested(&self) -> Interaction {
        match self {
            Self::OverrideDisabled { requested, .. } => *requested,
        }
    }
}

/// Decide a run's interaction: the request's choice when the feature allows
/// overrides, else the configured default; a disallowed override is refused
/// at submit, never silently downgraded.
pub fn resolve_interaction(
    slot: InteractionSlot,
    requested: Option<Interaction>,
    settings: &DaemonSettings,
) -> Result<InteractionDecision, InteractionRefused> {
    let (configured, allow_override) = slot.configured(settings);
    let interaction = match requested {
        Some(requested) if requested != configured && !allow_override => {
            return Err(InteractionRefused::OverrideDisabled {
                key: slot.key(),
                configured,
                requested,
            });
        }
        Some(requested) => requested,
        None => configured,
    };
    Ok(decision_for(interaction, settings))
}

/// The decision for an already-chosen mode: an interactive run gets its PTY
/// size from `daemon.terminal.{cols,rows}` as they are now (read at spawn,
/// so running terminals keep the size they started with).
pub fn decision_for(interaction: Interaction, settings: &DaemonSettings) -> InteractionDecision {
    let pty_size = match interaction {
        Interaction::Interactive => Some((settings.terminal.cols, settings.terminal.rows)),
        Interaction::Headless => None,
    };
    InteractionDecision {
        interaction,
        pty_size,
    }
}

impl InteractionDecision {
    /// Downgrade to piped I/O when the run cannot have a PTY (an ACP-launched
    /// agent or an agent without PTY support). The run then has no terminal;
    /// clients follow its event stream instead.
    pub fn headless_fallback(self) -> Self {
        Self {
            interaction: Interaction::Headless,
            pty_size: None,
        }
    }

    pub fn is_headless(&self) -> bool {
        self.interaction.is_headless()
    }
}

/// Turn a command's `--interactive` / `--headless` flags into a request.
/// Neither flag means "no preference". `--interactive` wins if a caller
/// somehow sets both to `true` (the catalogue declares them in conflict).
pub fn requested_from_flags(
    interactive: Option<bool>,
    headless: Option<bool>,
) -> Option<Interaction> {
    match (interactive, headless) {
        (Some(true), _) => Some(Interaction::Interactive),
        (_, Some(true)) => Some(Interaction::Headless),
        (Some(false), None) => Some(Interaction::Headless),
        (None, Some(false)) => Some(Interaction::Interactive),
        _ => None,
    }
}

#[cfg(test)]
mod retired_squad_setting_tests {
    //! The retired Squad interaction settings left the worker slots alone.
    use super::*;
    use crate::data::config::daemon::{DaemonSettings, Interaction};
    use crate::data::config::file::{ConfigFile, FileKind};
    use serde_json::json;
    use std::path::Path;

    #[test]
    fn worker_push_and_pull_can_still_run_headless() {
        let file = ConfigFile::parse(
            &json!({"daemon": {"features": {"worker": {
                "push": {"interaction": "headless", "allowOverride": false},
                "pull": {"interaction": "headless", "allowOverride": false}
            }}}})
            .to_string(),
            FileKind::Global,
            Path::new("config.json"),
        )
        .unwrap();
        let settings = DaemonSettings::from_merged(file.daemon.as_ref().unwrap());
        for slot in [InteractionSlot::WorkerPush, InteractionSlot::WorkerPull] {
            let decision = resolve_interaction(slot, None, &settings).unwrap();
            assert_eq!(decision.interaction, Interaction::Headless);
            assert_eq!(decision.pty_size, None);
            assert!(resolve_interaction(slot, Some(Interaction::Interactive), &settings).is_err());
        }
    }
}
