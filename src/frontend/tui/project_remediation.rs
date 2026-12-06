//! TUI wording of what to do about a refused project operation.
//!
//! Core project messages state the problem and name fixes only as `awman`
//! commands. The steps that name TUI places (the project list, a tab,
//! Project settings) live here, keyed by the error's stable code.

/// The TUI's next step for a project error code, if it has one.
pub(crate) fn remediation(code: &str) -> Option<&'static str> {
    match code {
        "project_not_found" => Some("Refresh the project list and select an existing project."),
        "project_owner_only" => {
            Some("Ask the owner to open Project settings on the machine that owns the project.")
        }
        "project_name_conflict" => Some("Or change the name in Project details."),
        "project_binding_duplicate" => Some("Remove the duplicate entry from Project details."),
        "project_no_bindings" => Some("Or use Add repository in Project details."),
        "project_binding_unavailable" => {
            Some("Or check the repositories listed in Project details.")
        }
        "project_needs_approval" => Some("Or approve it from Review changes in the project."),
        "project_setup_not_project_owned" | "project_default_agent_scope" => {
            Some("Or choose Project folder as Setup source in Project details.")
        }
        _ => None,
    }
}

/// The TUI's extra step when deleting a project fails with `code`.
pub(crate) fn delete_remediation(code: &str) -> Option<&'static str> {
    (code == "project_in_use").then_some("To delete the project, also close its idle tabs.")
}

/// `message`, followed by the TUI's next step for `code` when there is one.
pub(crate) fn with_remediation(message: &str, code: &str) -> String {
    match remediation(code) {
        Some(step) => format!("{}. {step}", message.trim_end_matches('.')),
        None => message.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tui_steps_follow_the_neutral_message_only_for_known_codes() {
        assert_eq!(
            with_remediation("project not found: web", "project_not_found"),
            "project not found: web. Refresh the project list and select an existing project."
        );
        assert_eq!(
            with_remediation("setup is in use", "project_in_use"),
            "setup is in use"
        );
        assert!(delete_remediation("project_in_use").is_some());
    }
}
