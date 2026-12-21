//! Workflow-mutation authority (WI 0180 D9), alongside — never inside — the
//! terminal input grant.
//!
//! Three separate authorities govern a frontend of an engine instance:
//!
//! - **view**: admission itself (snapshot, deltas, terminal replay);
//! - **workflow control**: the mutating frames below, decided once per frame
//!   by [`authorize`] from the frontend's role, access, view scope and key;
//! - **terminal input**: the hub's single `InputGrant` per terminal
//!   (`TakeControl`), unchanged. Control access never implies a grant and a
//!   grant never implies control; a read-only frontend gets neither.
//!
//! The rule is pure so every frontend side (the host's
//! `FrontendSession::handle`, a viewer that refuses locally before sending,
//! tests) applies the same decision.

use crate::data::frontend_protocol::{FrontendRole, ViewScope};
use crate::data::ids::TabId;

pub use crate::data::frontend_protocol::FrontendAccess;

/// Every mutating frontend action. View-level frames (`FocusTab`,
/// `Activity`, `Capabilities`, a view-only `Resize`) are not listed: they
/// are always allowed once admitted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ControlAction {
    Submit,
    Cancel,
    CancelCountdown,
    WorkflowRequest,
    DialogResponse,
    /// `project` is true for a tab opened in a named project.
    OpenTab {
        project: bool,
    },
    CloseTab,
    /// A mutating `ui.request`.
    UiRequest,
    Quit,
    TerminalInput,
    TerminalResize,
}

/// Why an action was refused. Each refusal is visible to the sender.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AuthorityRefusal {
    /// The frontend was admitted read-only.
    ReadOnly,
    /// The frontend is scoped to another tab, or the action is not tab-scoped.
    OutOfScope,
    /// Observers (secondary frontends) cannot do this.
    Observer,
    /// An observer can disconnect but cannot quit the owning instance.
    ObserverQuit,
    /// A resident instance is ended only by its owning feature.
    Resident,
    /// An API key never has the local owner's authority for this.
    ApiKey,
}

impl AuthorityRefusal {
    /// Stable error code, sent with the refusal notice.
    pub fn code(self) -> &'static str {
        match self {
            Self::ReadOnly => "control_read_only",
            Self::OutOfScope => "control_out_of_scope",
            Self::Observer | Self::ObserverQuit => "control_observer",
            Self::Resident => "instance_resident",
            Self::ApiKey => "control_api_key",
        }
    }

    pub fn message(self) -> &'static str {
        match self {
            Self::ReadOnly => "this viewer is read-only: it can inspect the run but not change it",
            Self::OutOfScope => "this viewer may only act on the tab it is attached to",
            Self::Observer => "observers cannot open project tabs",
            Self::ObserverQuit => "only the primary frontend can quit this instance",
            Self::Resident => "this instance is owned by a daemon feature and cannot be quit",
            Self::ApiKey => "an API key cannot do this",
        }
    }
}

/// The admitted frontend whose frame is being decided.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Caller {
    pub role: FrontendRole,
    pub access: FrontendAccess,
    pub view: Option<ViewScope>,
    pub api_key: bool,
}

/// Decide one mutating action. `tab` is the tab the frame names, if any;
/// `resident` is whether the instance is a resident (primary-less) one.
pub fn authorize(
    action: ControlAction,
    tab: Option<&TabId>,
    caller: &Caller,
    resident: bool,
) -> Result<(), AuthorityRefusal> {
    if caller.access == FrontendAccess::ReadOnly {
        return Err(AuthorityRefusal::ReadOnly);
    }
    if let Some(ViewScope::Tab(scope)) = &caller.view {
        if tab != Some(scope) {
            return Err(AuthorityRefusal::OutOfScope);
        }
    }
    match action {
        ControlAction::Quit if resident => Err(AuthorityRefusal::Resident),
        ControlAction::Quit if caller.role == FrontendRole::Secondary => {
            Err(AuthorityRefusal::ObserverQuit)
        }
        ControlAction::OpenTab { project: true } if caller.api_key => Err(AuthorityRefusal::ApiKey),
        ControlAction::OpenTab { project: true } if caller.role == FrontendRole::Secondary => {
            Err(AuthorityRefusal::Observer)
        }
        _ => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn caller(role: FrontendRole, access: FrontendAccess, view: Option<ViewScope>) -> Caller {
        Caller {
            role,
            access,
            view,
            api_key: false,
        }
    }

    const ALL: [ControlAction; 12] = [
        ControlAction::Submit,
        ControlAction::Cancel,
        ControlAction::CancelCountdown,
        ControlAction::WorkflowRequest,
        ControlAction::DialogResponse,
        ControlAction::OpenTab { project: false },
        ControlAction::OpenTab { project: true },
        ControlAction::CloseTab,
        ControlAction::UiRequest,
        ControlAction::Quit,
        ControlAction::TerminalInput,
        ControlAction::TerminalResize,
    ];

    #[test]
    fn read_only_refuses_every_mutation_including_input_and_countdowns() {
        let tab = TabId::new();
        let viewer = caller(
            FrontendRole::Secondary,
            FrontendAccess::ReadOnly,
            Some(ViewScope::Tab(tab.clone())),
        );
        for action in ALL {
            assert_eq!(
                authorize(action, Some(&tab), &viewer, false),
                Err(AuthorityRefusal::ReadOnly),
                "{action:?}"
            );
        }
    }

    #[test]
    fn a_tab_scoped_viewer_controls_only_its_tab() {
        let mine = TabId::new();
        let other = TabId::new();
        let viewer = caller(
            FrontendRole::Secondary,
            FrontendAccess::Control,
            Some(ViewScope::Tab(mine.clone())),
        );
        for action in [
            ControlAction::CancelCountdown,
            ControlAction::WorkflowRequest,
            ControlAction::DialogResponse,
            ControlAction::Cancel,
            ControlAction::TerminalInput,
        ] {
            assert_eq!(authorize(action, Some(&mine), &viewer, false), Ok(()));
            assert_eq!(
                authorize(action, Some(&other), &viewer, false),
                Err(AuthorityRefusal::OutOfScope)
            );
        }
        // Instance-wide actions are outside a tab scope.
        assert_eq!(
            authorize(ControlAction::Quit, None, &viewer, false),
            Err(AuthorityRefusal::OutOfScope)
        );
    }

    #[test]
    fn observers_and_api_keys_keep_their_project_restrictions() {
        let observer = caller(FrontendRole::Secondary, FrontendAccess::Control, None);
        assert_eq!(
            authorize(
                ControlAction::OpenTab { project: true },
                None,
                &observer,
                false
            ),
            Err(AuthorityRefusal::Observer)
        );
        assert_eq!(
            authorize(
                ControlAction::OpenTab { project: false },
                None,
                &observer,
                false
            ),
            Ok(())
        );
        let mut keyed = caller(FrontendRole::Primary, FrontendAccess::Control, None);
        keyed.api_key = true;
        assert_eq!(
            authorize(
                ControlAction::OpenTab { project: true },
                None,
                &keyed,
                false
            ),
            Err(AuthorityRefusal::ApiKey)
        );
    }

    #[test]
    fn a_resident_instance_cannot_be_quit_by_any_frontend() {
        for role in [FrontendRole::Primary, FrontendRole::Secondary] {
            let frontend = caller(role, FrontendAccess::Control, None);
            assert_eq!(
                authorize(ControlAction::Quit, None, &frontend, true),
                Err(AuthorityRefusal::Resident)
            );
            assert_eq!(
                authorize(ControlAction::Quit, None, &frontend, false),
                if role == FrontendRole::Primary {
                    Ok(())
                } else {
                    Err(AuthorityRefusal::ObserverQuit)
                }
            );
        }
    }

    #[test]
    fn refusals_have_stable_codes() {
        assert_eq!(AuthorityRefusal::Resident.code(), "instance_resident");
        assert_eq!(AuthorityRefusal::ReadOnly.code(), "control_read_only");
    }
}
