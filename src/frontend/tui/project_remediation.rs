//! TUI wording of what to do about a refused project operation.
//!
//! Core project messages state the problem and name fixes only as `awman`
//! commands. The steps that name TUI places (the project list, a tab,
//! Project settings) live here, keyed by the error's typed code.

use crate::data::project::ProjectErrorCode;

/// The TUI's next step for a project error code, if it has one.
pub(crate) fn remediation(code: ProjectErrorCode) -> Option<&'static str> {
    use ProjectErrorCode as C;
    match code {
        C::ProjectNotFound => Some("Refresh the project list and select an existing project."),
        C::ProjectOwnerOnly => {
            Some("Ask the owner to open Project settings on the machine that owns the project.")
        }
        C::ProjectNameConflict => Some("Or change the name in Project details."),
        C::ProjectBindingDuplicate => Some("Remove the duplicate entry from Project details."),
        C::ProjectNoBindings => Some("Or use Add repository in Project details."),
        C::ProjectBindingUnavailable => {
            Some("Or check the repositories listed in Project details.")
        }
        C::ProjectNeedsApproval => Some("Or approve it from Review changes in the project."),
        C::ProjectSetupNotProjectOwned | C::ProjectDefaultAgentScope => {
            Some("Or choose Project folder as Setup source in Project details.")
        }
        _ => None,
    }
}

/// The TUI's extra step when deleting a project fails with `code`.
pub(crate) fn delete_remediation(code: ProjectErrorCode) -> Option<&'static str> {
    (code == ProjectErrorCode::ProjectInUse)
        .then_some("To delete the project, also close its idle tabs.")
}

/// `message`, followed by the TUI's next step for `code` when there is one.
pub(crate) fn with_remediation(message: &str, code: ProjectErrorCode) -> String {
    match remediation(code) {
        Some(step) => format!("{}. {step}", message.trim_end_matches('.')),
        None => message.to_string(),
    }
}

/// [`with_remediation`] for a code as the wire spells it; a code that is not
/// a project code has no TUI step.
pub(crate) fn with_wire_remediation(message: &str, code: &str) -> String {
    match ProjectErrorCode::from_wire(code) {
        Some(code) => with_remediation(message, code),
        None => message.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tui_steps_follow_the_neutral_message_only_for_known_codes() {
        assert_eq!(
            with_wire_remediation("project not found: web", "project_not_found"),
            "project not found: web. Refresh the project list and select an existing project."
        );
        assert_eq!(
            with_remediation("setup is in use", ProjectErrorCode::ProjectInUse),
            "setup is in use"
        );
        assert_eq!(
            with_wire_remediation("daemon restarted", "daemon_restarted"),
            "daemon restarted"
        );
        assert!(delete_remediation(ProjectErrorCode::ProjectInUse).is_some());
    }
}
