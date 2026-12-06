//! The stable code of a project failure (WI 0045 §11.5).
//!
//! One typed code per condition, spelled on the wire exactly as before
//! (`project_not_found`, ...). Project operations, editor issues and the
//! project failures of a command all carry this type, so a code cannot be
//! misspelled and its HTTP status is decided in one place.

/// A project failure's code. Serialized in `snake_case`, which is the wire
/// spelling clients branch on.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProjectErrorCode {
    IncompatibleRepoPolicy,
    NotFound,
    InvalidRequest,
    ProjectAdmissionAdoptionRequired,
    ProjectAdmissionCallerMismatch,
    ProjectAdmissionConfigChanged,
    ProjectAdmissionExpired,
    ProjectAdmissionImageChanged,
    ProjectAdmissionJobMismatch,
    ProjectAdmissionProjectChanged,
    ProjectAdmissionReplayed,
    ProjectAdmissionRevoked,
    ProjectAdmissionRunMismatch,
    ProjectAdmissionSourceChanged,
    ProjectAdmissionStorage,
    ProjectAdmissionTargetMismatch,
    ProjectAdmissionUnauthorized,
    ProjectAdmissionUnavailable,
    ProjectAdmissionUnknown,
    ProjectAdmissionUnsupported,
    ProjectAdmissionVersionUnsupported,
    ProjectAdmissionWouldWiden,
    ProjectAgentDirsUnsupported,
    ProjectAgentImageUnavailable,
    ProjectAlreadyApproved,
    ProjectApprovalBaselineInvalid,
    ProjectAuthoringRefused,
    ProjectBindingDuplicate,
    ProjectBindingIdDuplicate,
    ProjectBindingNotGitRoot,
    ProjectBindingOverlap,
    ProjectBindingSubmodule,
    ProjectBindingSymlink,
    ProjectBindingUnauthorized,
    ProjectBindingUnavailable,
    ProjectConfigInvalid,
    ProjectConfigKeyInvalid,
    ProjectConfigMetadata,
    ProjectConfigScope,
    ProjectConfigValueInvalid,
    ProjectContextScope,
    ProjectDefaultAgentInvalid,
    ProjectDefaultAgentScope,
    ProjectDirConflict,
    ProjectDirNameInvalid,
    ProjectDuplicateId,
    ProjectInUse,
    ProjectIntegrity,
    ProjectInvalid,
    ProjectIo,
    ProjectJobAdmissionRequired,
    ProjectLeaseUnsupported,
    ProjectMalformed,
    ProjectMountScopeInvalid,
    ProjectMountScopeRequired,
    ProjectNameConflict,
    ProjectNameControlCharacter,
    ProjectNameEmpty,
    ProjectNameInvalid,
    ProjectNameReserved,
    ProjectNameTooLong,
    ProjectNeedsApproval,
    ProjectNoBindings,
    ProjectNotFound,
    ProjectObserverForbidden,
    ProjectOperationUnavailable,
    ProjectOrderInvalid,
    ProjectOwnerOnly,
    ProjectPlanMissing,
    ProjectPrimaryNotInProject,
    ProjectPrimaryRequired,
    ProjectPromptUndeliverable,
    ProjectRemoteMismatch,
    ProjectRemoteMissing,
    ProjectRemoteUrlInvalid,
    ProjectRepoConfigInvalid,
    ProjectRevisionConflict,
    ProjectRootNotAbsolute,
    ProjectRuntimeUnsupported,
    ProjectSchemaUnsupported,
    ProjectSelectorConflict,
    ProjectSelectorInvalid,
    ProjectSetupMissing,
    ProjectSetupNotProjectOwned,
    ProjectSetupSourceInvalid,
    ProjectSlugConflict,
    ProjectSlugDuplicate,
    ProjectSlugInvalid,
    ProjectSymlinkEscape,
    ProjectUnavailable,
    ProjectUseMarkerChanged,
    ProjectUseOwnerAmbiguous,
    ProjectUseOwnerLive,
    ProjectUseRuntimeLive,
    ProjectUseRuntimeUnqueryable,
    ProjectWorkspaceInvalid,
    ProjectWorktreeBranchMismatch,
    ProjectWorktreeFailed,
    ProjectWorktreePlainDirectory,
    ProjectWorktreeRecreateBlocked,
    WorkflowRunInProgress,
}

impl ProjectErrorCode {
    /// The code a wire spelling names, `None` for a code that is not a
    /// project code (a failure from outside the project layer).
    pub fn from_wire(code: &str) -> Option<Self> {
        serde_json::from_value(serde_json::Value::String(code.into())).ok()
    }

    /// The wire spelling.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::IncompatibleRepoPolicy => "incompatible_repo_policy",
            Self::NotFound => "not_found",
            Self::InvalidRequest => "invalid_request",
            Self::ProjectAdmissionAdoptionRequired => "project_admission_adoption_required",
            Self::ProjectAdmissionCallerMismatch => "project_admission_caller_mismatch",
            Self::ProjectAdmissionConfigChanged => "project_admission_config_changed",
            Self::ProjectAdmissionExpired => "project_admission_expired",
            Self::ProjectAdmissionImageChanged => "project_admission_image_changed",
            Self::ProjectAdmissionJobMismatch => "project_admission_job_mismatch",
            Self::ProjectAdmissionProjectChanged => "project_admission_project_changed",
            Self::ProjectAdmissionReplayed => "project_admission_replayed",
            Self::ProjectAdmissionRevoked => "project_admission_revoked",
            Self::ProjectAdmissionRunMismatch => "project_admission_run_mismatch",
            Self::ProjectAdmissionSourceChanged => "project_admission_source_changed",
            Self::ProjectAdmissionStorage => "project_admission_storage",
            Self::ProjectAdmissionTargetMismatch => "project_admission_target_mismatch",
            Self::ProjectAdmissionUnauthorized => "project_admission_unauthorized",
            Self::ProjectAdmissionUnavailable => "project_admission_unavailable",
            Self::ProjectAdmissionUnknown => "project_admission_unknown",
            Self::ProjectAdmissionUnsupported => "project_admission_unsupported",
            Self::ProjectAdmissionVersionUnsupported => "project_admission_version_unsupported",
            Self::ProjectAdmissionWouldWiden => "project_admission_would_widen",
            Self::ProjectAgentDirsUnsupported => "project_agent_dirs_unsupported",
            Self::ProjectAgentImageUnavailable => "project_agent_image_unavailable",
            Self::ProjectAlreadyApproved => "project_already_approved",
            Self::ProjectApprovalBaselineInvalid => "project_approval_baseline_invalid",
            Self::ProjectAuthoringRefused => "project_authoring_refused",
            Self::ProjectBindingDuplicate => "project_binding_duplicate",
            Self::ProjectBindingIdDuplicate => "project_binding_id_duplicate",
            Self::ProjectBindingNotGitRoot => "project_binding_not_git_root",
            Self::ProjectBindingOverlap => "project_binding_overlap",
            Self::ProjectBindingSubmodule => "project_binding_submodule",
            Self::ProjectBindingSymlink => "project_binding_symlink",
            Self::ProjectBindingUnauthorized => "project_binding_unauthorized",
            Self::ProjectBindingUnavailable => "project_binding_unavailable",
            Self::ProjectConfigInvalid => "project_config_invalid",
            Self::ProjectConfigKeyInvalid => "project_config_key_invalid",
            Self::ProjectConfigMetadata => "project_config_metadata",
            Self::ProjectConfigScope => "project_config_scope",
            Self::ProjectConfigValueInvalid => "project_config_value_invalid",
            Self::ProjectContextScope => "project_context_scope",
            Self::ProjectDefaultAgentInvalid => "project_default_agent_invalid",
            Self::ProjectDefaultAgentScope => "project_default_agent_scope",
            Self::ProjectDirConflict => "project_dir_conflict",
            Self::ProjectDirNameInvalid => "project_dir_name_invalid",
            Self::ProjectDuplicateId => "project_duplicate_id",
            Self::ProjectInUse => "project_in_use",
            Self::ProjectIntegrity => "project_integrity",
            Self::ProjectInvalid => "project_invalid",
            Self::ProjectIo => "project_io",
            Self::ProjectJobAdmissionRequired => "project_job_admission_required",
            Self::ProjectLeaseUnsupported => "project_lease_unsupported",
            Self::ProjectMalformed => "project_malformed",
            Self::ProjectMountScopeInvalid => "project_mount_scope_invalid",
            Self::ProjectMountScopeRequired => "project_mount_scope_required",
            Self::ProjectNameConflict => "project_name_conflict",
            Self::ProjectNameControlCharacter => "project_name_control_character",
            Self::ProjectNameEmpty => "project_name_empty",
            Self::ProjectNameInvalid => "project_name_invalid",
            Self::ProjectNameReserved => "project_name_reserved",
            Self::ProjectNameTooLong => "project_name_too_long",
            Self::ProjectNeedsApproval => "project_needs_approval",
            Self::ProjectNoBindings => "project_no_bindings",
            Self::ProjectNotFound => "project_not_found",
            Self::ProjectObserverForbidden => "project_observer_forbidden",
            Self::ProjectOperationUnavailable => "project_operation_unavailable",
            Self::ProjectOrderInvalid => "project_order_invalid",
            Self::ProjectOwnerOnly => "project_owner_only",
            Self::ProjectPlanMissing => "project_plan_missing",
            Self::ProjectPrimaryNotInProject => "project_primary_not_in_project",
            Self::ProjectPrimaryRequired => "project_primary_required",
            Self::ProjectPromptUndeliverable => "project_prompt_undeliverable",
            Self::ProjectRemoteMismatch => "project_remote_mismatch",
            Self::ProjectRemoteMissing => "project_remote_missing",
            Self::ProjectRemoteUrlInvalid => "project_remote_url_invalid",
            Self::ProjectRepoConfigInvalid => "project_repo_config_invalid",
            Self::ProjectRevisionConflict => "project_revision_conflict",
            Self::ProjectRootNotAbsolute => "project_root_not_absolute",
            Self::ProjectRuntimeUnsupported => "project_runtime_unsupported",
            Self::ProjectSchemaUnsupported => "project_schema_unsupported",
            Self::ProjectSelectorConflict => "project_selector_conflict",
            Self::ProjectSelectorInvalid => "project_selector_invalid",
            Self::ProjectSetupMissing => "project_setup_missing",
            Self::ProjectSetupNotProjectOwned => "project_setup_not_project_owned",
            Self::ProjectSetupSourceInvalid => "project_setup_source_invalid",
            Self::ProjectSlugConflict => "project_slug_conflict",
            Self::ProjectSlugDuplicate => "project_slug_duplicate",
            Self::ProjectSlugInvalid => "project_slug_invalid",
            Self::ProjectSymlinkEscape => "project_symlink_escape",
            Self::ProjectUnavailable => "project_unavailable",
            Self::ProjectUseMarkerChanged => "project_use_marker_changed",
            Self::ProjectUseOwnerAmbiguous => "project_use_owner_ambiguous",
            Self::ProjectUseOwnerLive => "project_use_owner_live",
            Self::ProjectUseRuntimeLive => "project_use_runtime_live",
            Self::ProjectUseRuntimeUnqueryable => "project_use_runtime_unqueryable",
            Self::ProjectWorkspaceInvalid => "project_workspace_invalid",
            Self::ProjectWorktreeBranchMismatch => "project_worktree_branch_mismatch",
            Self::ProjectWorktreeFailed => "project_worktree_failed",
            Self::ProjectWorktreePlainDirectory => "project_worktree_plain_directory",
            Self::ProjectWorktreeRecreateBlocked => "project_worktree_recreate_blocked",
            Self::WorkflowRunInProgress => "workflow_run_in_progress",
        }
    }

    /// The HTTP status of a failure with this code (WI 0045 §11.5): a
    /// missing project is 404, a refusal to act on someone else's project
    /// 403, a conflict with the project's current state 409, a malformed
    /// request 400 (`invalid_request`, the API-wide code and status), and
    /// anything else the project cannot do 422.
    pub fn http_status(self) -> u16 {
        match self {
            Self::InvalidRequest => 400,
            Self::NotFound | Self::ProjectNotFound => 404,
            Self::ProjectBindingUnauthorized | Self::ProjectObserverForbidden => 403,
            Self::ProjectDirConflict
            | Self::ProjectInUse
            | Self::ProjectNameConflict
            | Self::ProjectNeedsApproval
            | Self::ProjectRevisionConflict => 409,
            Self::IncompatibleRepoPolicy
            | Self::ProjectAdmissionAdoptionRequired
            | Self::ProjectAdmissionCallerMismatch
            | Self::ProjectAdmissionConfigChanged
            | Self::ProjectAdmissionExpired
            | Self::ProjectAdmissionImageChanged
            | Self::ProjectAdmissionJobMismatch
            | Self::ProjectAdmissionProjectChanged
            | Self::ProjectAdmissionReplayed
            | Self::ProjectAdmissionRevoked
            | Self::ProjectAdmissionRunMismatch
            | Self::ProjectAdmissionSourceChanged
            | Self::ProjectAdmissionStorage
            | Self::ProjectAdmissionTargetMismatch
            | Self::ProjectAdmissionUnauthorized
            | Self::ProjectAdmissionUnavailable
            | Self::ProjectAdmissionUnknown
            | Self::ProjectAdmissionUnsupported
            | Self::ProjectAdmissionVersionUnsupported
            | Self::ProjectAdmissionWouldWiden
            | Self::ProjectAgentDirsUnsupported
            | Self::ProjectAgentImageUnavailable
            | Self::ProjectAlreadyApproved
            | Self::ProjectApprovalBaselineInvalid
            | Self::ProjectAuthoringRefused
            | Self::ProjectBindingDuplicate
            | Self::ProjectBindingIdDuplicate
            | Self::ProjectBindingNotGitRoot
            | Self::ProjectBindingOverlap
            | Self::ProjectBindingSubmodule
            | Self::ProjectBindingSymlink
            | Self::ProjectBindingUnavailable
            | Self::ProjectConfigInvalid
            | Self::ProjectConfigKeyInvalid
            | Self::ProjectConfigMetadata
            | Self::ProjectConfigScope
            | Self::ProjectConfigValueInvalid
            | Self::ProjectContextScope
            | Self::ProjectDefaultAgentInvalid
            | Self::ProjectDefaultAgentScope
            | Self::ProjectDirNameInvalid
            | Self::ProjectDuplicateId
            | Self::ProjectIntegrity
            | Self::ProjectInvalid
            | Self::ProjectIo
            | Self::ProjectJobAdmissionRequired
            | Self::ProjectLeaseUnsupported
            | Self::ProjectMalformed
            | Self::ProjectMountScopeInvalid
            | Self::ProjectMountScopeRequired
            | Self::ProjectNameControlCharacter
            | Self::ProjectNameEmpty
            | Self::ProjectNameInvalid
            | Self::ProjectNameReserved
            | Self::ProjectNameTooLong
            | Self::ProjectNoBindings
            | Self::ProjectOperationUnavailable
            | Self::ProjectOrderInvalid
            | Self::ProjectOwnerOnly
            | Self::ProjectPlanMissing
            | Self::ProjectPrimaryNotInProject
            | Self::ProjectPrimaryRequired
            | Self::ProjectPromptUndeliverable
            | Self::ProjectRemoteMismatch
            | Self::ProjectRemoteMissing
            | Self::ProjectRemoteUrlInvalid
            | Self::ProjectRepoConfigInvalid
            | Self::ProjectRootNotAbsolute
            | Self::ProjectRuntimeUnsupported
            | Self::ProjectSchemaUnsupported
            | Self::ProjectSelectorConflict
            | Self::ProjectSelectorInvalid
            | Self::ProjectSetupMissing
            | Self::ProjectSetupNotProjectOwned
            | Self::ProjectSetupSourceInvalid
            | Self::ProjectSlugConflict
            | Self::ProjectSlugDuplicate
            | Self::ProjectSlugInvalid
            | Self::ProjectSymlinkEscape
            | Self::ProjectUnavailable
            | Self::ProjectUseMarkerChanged
            | Self::ProjectUseOwnerAmbiguous
            | Self::ProjectUseOwnerLive
            | Self::ProjectUseRuntimeLive
            | Self::ProjectUseRuntimeUnqueryable
            | Self::ProjectWorkspaceInvalid
            | Self::ProjectWorktreeBranchMismatch
            | Self::ProjectWorktreeFailed
            | Self::ProjectWorktreePlainDirectory
            | Self::ProjectWorktreeRecreateBlocked
            | Self::WorkflowRunInProgress => 422,
        }
    }
}

impl std::fmt::Display for ProjectErrorCode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

#[cfg(test)]
mod tests {
    use super::ProjectErrorCode;

    /// `as_str` is the serde spelling, so the wire and the text agree.
    #[test]
    fn the_wire_spelling_is_the_serde_spelling() {
        for code in [
            ProjectErrorCode::IncompatibleRepoPolicy,
            ProjectErrorCode::NotFound,
            ProjectErrorCode::InvalidRequest,
            ProjectErrorCode::ProjectAdmissionAdoptionRequired,
            ProjectErrorCode::ProjectAdmissionCallerMismatch,
            ProjectErrorCode::ProjectAdmissionConfigChanged,
            ProjectErrorCode::ProjectAdmissionExpired,
            ProjectErrorCode::ProjectAdmissionImageChanged,
            ProjectErrorCode::ProjectAdmissionJobMismatch,
            ProjectErrorCode::ProjectAdmissionProjectChanged,
            ProjectErrorCode::ProjectAdmissionReplayed,
            ProjectErrorCode::ProjectAdmissionRevoked,
            ProjectErrorCode::ProjectAdmissionRunMismatch,
            ProjectErrorCode::ProjectAdmissionSourceChanged,
            ProjectErrorCode::ProjectAdmissionStorage,
            ProjectErrorCode::ProjectAdmissionTargetMismatch,
            ProjectErrorCode::ProjectAdmissionUnauthorized,
            ProjectErrorCode::ProjectAdmissionUnavailable,
            ProjectErrorCode::ProjectAdmissionUnknown,
            ProjectErrorCode::ProjectAdmissionUnsupported,
            ProjectErrorCode::ProjectAdmissionVersionUnsupported,
            ProjectErrorCode::ProjectAdmissionWouldWiden,
            ProjectErrorCode::ProjectAgentDirsUnsupported,
            ProjectErrorCode::ProjectAgentImageUnavailable,
            ProjectErrorCode::ProjectAlreadyApproved,
            ProjectErrorCode::ProjectApprovalBaselineInvalid,
            ProjectErrorCode::ProjectAuthoringRefused,
            ProjectErrorCode::ProjectBindingDuplicate,
            ProjectErrorCode::ProjectBindingIdDuplicate,
            ProjectErrorCode::ProjectBindingNotGitRoot,
            ProjectErrorCode::ProjectBindingOverlap,
            ProjectErrorCode::ProjectBindingSubmodule,
            ProjectErrorCode::ProjectBindingSymlink,
            ProjectErrorCode::ProjectBindingUnauthorized,
            ProjectErrorCode::ProjectBindingUnavailable,
            ProjectErrorCode::ProjectConfigInvalid,
            ProjectErrorCode::ProjectConfigKeyInvalid,
            ProjectErrorCode::ProjectConfigMetadata,
            ProjectErrorCode::ProjectConfigScope,
            ProjectErrorCode::ProjectConfigValueInvalid,
            ProjectErrorCode::ProjectContextScope,
            ProjectErrorCode::ProjectDefaultAgentInvalid,
            ProjectErrorCode::ProjectDefaultAgentScope,
            ProjectErrorCode::ProjectDirConflict,
            ProjectErrorCode::ProjectDirNameInvalid,
            ProjectErrorCode::ProjectDuplicateId,
            ProjectErrorCode::ProjectInUse,
            ProjectErrorCode::ProjectIntegrity,
            ProjectErrorCode::ProjectInvalid,
            ProjectErrorCode::ProjectIo,
            ProjectErrorCode::ProjectJobAdmissionRequired,
            ProjectErrorCode::ProjectLeaseUnsupported,
            ProjectErrorCode::ProjectMalformed,
            ProjectErrorCode::ProjectMountScopeInvalid,
            ProjectErrorCode::ProjectMountScopeRequired,
            ProjectErrorCode::ProjectNameConflict,
            ProjectErrorCode::ProjectNameControlCharacter,
            ProjectErrorCode::ProjectNameEmpty,
            ProjectErrorCode::ProjectNameInvalid,
            ProjectErrorCode::ProjectNameReserved,
            ProjectErrorCode::ProjectNameTooLong,
            ProjectErrorCode::ProjectNeedsApproval,
            ProjectErrorCode::ProjectNoBindings,
            ProjectErrorCode::ProjectNotFound,
            ProjectErrorCode::ProjectObserverForbidden,
            ProjectErrorCode::ProjectOperationUnavailable,
            ProjectErrorCode::ProjectOrderInvalid,
            ProjectErrorCode::ProjectOwnerOnly,
            ProjectErrorCode::ProjectPlanMissing,
            ProjectErrorCode::ProjectPrimaryNotInProject,
            ProjectErrorCode::ProjectPrimaryRequired,
            ProjectErrorCode::ProjectPromptUndeliverable,
            ProjectErrorCode::ProjectRemoteMismatch,
            ProjectErrorCode::ProjectRemoteMissing,
            ProjectErrorCode::ProjectRemoteUrlInvalid,
            ProjectErrorCode::ProjectRepoConfigInvalid,
            ProjectErrorCode::ProjectRevisionConflict,
            ProjectErrorCode::ProjectRootNotAbsolute,
            ProjectErrorCode::ProjectRuntimeUnsupported,
            ProjectErrorCode::ProjectSchemaUnsupported,
            ProjectErrorCode::ProjectSelectorConflict,
            ProjectErrorCode::ProjectSelectorInvalid,
            ProjectErrorCode::ProjectSetupMissing,
            ProjectErrorCode::ProjectSetupNotProjectOwned,
            ProjectErrorCode::ProjectSetupSourceInvalid,
            ProjectErrorCode::ProjectSlugConflict,
            ProjectErrorCode::ProjectSlugDuplicate,
            ProjectErrorCode::ProjectSlugInvalid,
            ProjectErrorCode::ProjectSymlinkEscape,
            ProjectErrorCode::ProjectUnavailable,
            ProjectErrorCode::ProjectUseMarkerChanged,
            ProjectErrorCode::ProjectUseOwnerAmbiguous,
            ProjectErrorCode::ProjectUseOwnerLive,
            ProjectErrorCode::ProjectUseRuntimeLive,
            ProjectErrorCode::ProjectUseRuntimeUnqueryable,
            ProjectErrorCode::ProjectWorkspaceInvalid,
            ProjectErrorCode::ProjectWorktreeBranchMismatch,
            ProjectErrorCode::ProjectWorktreeFailed,
            ProjectErrorCode::ProjectWorktreePlainDirectory,
            ProjectErrorCode::ProjectWorktreeRecreateBlocked,
            ProjectErrorCode::WorkflowRunInProgress,
        ] {
            assert_eq!(
                serde_json::to_value(code).unwrap(),
                serde_json::Value::String(code.as_str().into())
            );
        }
    }
}
