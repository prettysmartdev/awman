//! Project action projection: which management actions a caller may be
//! offered for a project, with contextual help (WI 0118, F11).
//!
//! The TUI and browser render exactly this projection (key hints, buttons,
//! owner-shell guidance); they never decide availability themselves. Its help
//! text is complete and names fixes only as `awman` commands, so frontends
//! show it as is and use the unavailable reason only to disable the action.
//! The projection is advisory presentation data: every operation re-checks
//! authority when it runs.
use crate::data::project::{
    lease::{ProjectLeaseStore, ProjectUseOwner},
    BindingSource, ProjectActionProjection, ProjectActionState, ProjectActionUnavailable,
    ProjectManagementAction, ProjectRecord, ProjectStatus,
};

/// Who is asking, as far as management actions are concerned.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ActionCaller {
    /// The local owner (CLI or TUI on this machine).
    LocalOwner,
    /// A browser primary acting within its launch-context roots.
    Browser,
    /// An API-key caller.
    ApiKey,
    /// Any read-only observer (every secondary frontend).
    Observer,
}

impl ActionCaller {
    pub fn is_local_owner(self) -> bool {
        self == Self::LocalOwner
    }
}

/// What Layer 2 knows about a project's current use when it builds the
/// projection. Unknown use is reported as in use for destructive actions.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ProjectUseState {
    /// Open tabs (sessions) of this project in the asking instance.
    pub open_sessions: usize,
    /// Durable lifecycle markers (sessions, jobs, runs, operations).
    pub lifecycle_uses: usize,
    /// Writable project-setup mounts (block every metadata/config save).
    pub writable_setup: usize,
    /// Markers a crash left behind that are not reconciled yet.
    pub unreconciled: usize,
    /// The lease store could not be read: fail closed.
    pub unknown: bool,
}

impl ProjectUseState {
    /// Read the durable markers for `record` from `leases`.
    pub fn from_leases(leases: &ProjectLeaseStore, record: &ProjectRecord) -> Self {
        match leases.outstanding_uses(record.metadata.id) {
            Ok(uses) => Self {
                open_sessions: 0,
                lifecycle_uses: uses.len(),
                writable_setup: uses
                    .iter()
                    .filter(|u| matches!(u.owner, ProjectUseOwner::WritableSetup(_)))
                    .count(),
                unreconciled: leases.abandoned_uses(&uses),
                unknown: false,
            },
            Err(_) => Self {
                unknown: true,
                ..Self::default()
            },
        }
    }
}

/// Whether a host path is visible to a non-owner caller.
type VisibleRoot = Box<dyn Fn(&std::path::Path) -> bool + Send + Sync>;

/// Builds the projection for one record and caller.
pub struct ProjectActions {
    caller: ActionCaller,
    /// Whether every local binding is visible to a non-owner caller.
    visible: Option<VisibleRoot>,
    leases: Option<ProjectLeaseStore>,
    open_sessions: usize,
}

/// The owner-shell guidance a browser or API-key caller sees.
fn owner_shell(command: &str) -> String {
    format!("Only the local owner can do this: run `awman project {command}` on the machine that owns the project.")
}

impl ProjectActions {
    pub fn new(caller: ActionCaller) -> Self {
        Self {
            caller,
            visible: None,
            leases: None,
            open_sessions: 0,
        }
    }

    /// The caller an instance projection is built for: the local owner, or a
    /// browser primary limited to its launch-context roots.
    pub fn for_authorizer(authorizer: &super::session::BindingAuthorizer<'_>) -> Self {
        use super::session::BindingAuthorizer;
        let caller = match authorizer {
            BindingAuthorizer::LocalOwner => ActionCaller::LocalOwner,
            BindingAuthorizer::LaunchContext { .. } => ActionCaller::Browser,
            BindingAuthorizer::ApiPolicy { .. } | BindingAuthorizer::Pinned { .. } => {
                ActionCaller::ApiKey
            }
        };
        let mut this = Self::new(caller);
        if !authorizer.is_local_owner() {
            // Resolve the visible roots once; a non-owner never edits a
            // project it cannot see completely.
            let roots: Vec<std::path::PathBuf> = match authorizer {
                BindingAuthorizer::LaunchContext { roots } => roots
                    .iter()
                    .map(|r| r.canonicalize().unwrap_or_else(|_| r.clone()))
                    .collect(),
                BindingAuthorizer::ApiPolicy { policy, .. } => policy
                    .workdirs
                    .iter()
                    .chain(&policy.workdir_roots)
                    .map(|r| r.canonicalize().unwrap_or_else(|_| r.clone()))
                    .collect(),
                BindingAuthorizer::Pinned { previous } => previous
                    .bindings
                    .iter()
                    .map(|b| b.host_root.clone())
                    .collect(),
                BindingAuthorizer::LocalOwner => vec![],
            };
            this.visible = Some(Box::new(move |path: &std::path::Path| {
                roots.iter().any(|r| path.starts_with(r))
            }));
        }
        this
    }

    /// The caller is a read-only observer: nothing is offered but reading.
    pub fn observer(mut self, observer: bool) -> Self {
        if observer {
            self.caller = ActionCaller::Observer;
        }
        self
    }

    /// Read durable lifecycle markers from this store for every projection.
    pub fn with_leases(mut self, leases: &ProjectLeaseStore) -> Self {
        self.leases = Some(leases.clone());
        self
    }

    /// Open tabs of the project in the asking instance (deletion is refused
    /// while any is open).
    pub fn with_open_sessions(mut self, open: usize) -> Self {
        self.open_sessions = open;
        self
    }

    pub fn caller(&self) -> ActionCaller {
        self.caller
    }

    fn all_visible(&self, record: &ProjectRecord) -> bool {
        match &self.visible {
            None => true,
            Some(visible) => record.metadata.repos.iter().all(|r| match &r.source {
                BindingSource::Local { root } => visible(root),
                BindingSource::Remote { .. } => true,
            }),
        }
    }

    /// The projection for one record, reading use state from the configured
    /// lease store.
    pub fn project(&self, record: &ProjectRecord) -> ProjectActionProjection {
        let mut uses = match &self.leases {
            Some(leases) => ProjectUseState::from_leases(leases, record),
            None => ProjectUseState::default(),
        };
        uses.open_sessions = self.open_sessions;
        self.project_with(record, uses)
    }

    /// The projection for one record and an explicit use state.
    pub fn project_with(
        &self,
        record: &ProjectRecord,
        uses: ProjectUseState,
    ) -> ProjectActionProjection {
        decide(
            self.caller,
            record.status == ProjectStatus::Ready,
            self.all_visible(record),
            &record.metadata.name.to_string(),
            &record.dir_name.to_string(),
            uses,
        )
    }
}

/// The pure decision behind [`ProjectActions::project_with`].
pub fn decide(
    caller: ActionCaller,
    approved: bool,
    visible: bool,
    name: &str,
    dir_name: &str,
    uses: ProjectUseState,
) -> ProjectActionProjection {
    use ProjectActionUnavailable as U;
    use ProjectManagementAction as A;
    let quoted = shell_quote(name);
    let state = |action, unavailable: Option<U>, label: &str, hint: String| ProjectActionState {
        action,
        unavailable,
        label: label.into(),
        hint,
    };
    let busy_setup_hint = || {
        format!("You can edit a draft now, but saving waits for the setup lease. `awman project edit {quoted} --dry-run` shows what holds it; finish active runs or follow the recovery steps it shows, then retry.")
    };
    let observer_hint = || {
        "Read-only observers can view projects but not change them. Ask the local owner to make the change.".to_string()
    };
    let mut actions = Vec::new();

    // Open the editor (read the baseline or the repair review).
    actions.push(match caller {
        _ if !visible => state(
            A::OpenEditor,
            Some(U::BindingUnauthorized),
            "Edit",
            "This project binds directories outside the ones you may open. Select an authorized project or ask the local owner to review its bindings.".into(),
        ),
        _ if !approved => state(
            A::OpenEditor,
            None,
            "Review",
            "This project changed outside awman. Review what changed; it stays read-only until the local owner approves it.".into(),
        ),
        _ => state(
            A::OpenEditor,
            None,
            "Edit",
            "Edit name, repositories, primary, setup source and settings.".into(),
        ),
    });

    // Metadata edits (name, repositories, primary, setup source).
    let busy_setup = uses.unknown || uses.writable_setup > 0;
    actions.push(match caller {
        ActionCaller::Observer => {
            state(A::EditMetadata, Some(U::Observer), "Save", observer_hint())
        }
        _ if !visible => state(
            A::EditMetadata,
            Some(U::BindingUnauthorized),
            "Save",
            "You may only change projects whose every directory you may open. Ask the local owner to review the bindings or make this change.".into(),
        ),
        _ if !approved => state(
            A::EditMetadata,
            Some(U::NeedsApproval),
            "Save",
            if caller.is_local_owner() {
                format!("Approve the changed project first (`awman project approve {quoted}`).")
            } else {
                owner_shell(&format!("approve {quoted}"))
            },
        ),
        _ if busy_setup => state(
            A::EditMetadata,
            None,
            "Save",
            busy_setup_hint(),
        ),
        _ => state(
            A::EditMetadata,
            None,
            "Save",
            "Save the name, repositories, primary and setup source.".into(),
        ),
    });

    // Ordinary project configuration (owner-only).
    actions.push(match caller {
        ActionCaller::Observer => state(A::EditConfig, Some(U::Observer), "Settings", observer_hint()),
        ActionCaller::Browser | ActionCaller::ApiKey => state(
            A::EditConfig,
            Some(U::OwnerOnly),
            "Settings",
            owner_shell(&format!("edit {quoted} --config-set KEY=VALUE")),
        ),
        ActionCaller::LocalOwner if !approved => state(
            A::EditConfig,
            Some(U::NeedsApproval),
            "Settings",
            format!("Approve the changed project first (`awman project approve {quoted}`)."),
        ),
        ActionCaller::LocalOwner if busy_setup => state(
            A::EditConfig,
            None,
            "Settings",
            busy_setup_hint(),
        ),
        ActionCaller::LocalOwner => state(
            A::EditConfig,
            None,
            "Settings",
            "Change this project's settings; each shows its effective value and where it comes from.".into(),
        ),
    });

    // Approval (owner-only).
    actions.push(match caller {
        ActionCaller::Observer => state(A::Approve, Some(U::Observer), "Approve", observer_hint()),
        ActionCaller::Browser | ActionCaller::ApiKey if approved => state(
            A::Approve,
            Some(U::NotApplicable),
            "Approve",
            "This project is approved.".into(),
        ),
        ActionCaller::Browser | ActionCaller::ApiKey => state(
            A::Approve,
            Some(U::OwnerOnly),
            "Approve",
            owner_shell(&format!("approve {quoted}")),
        ),
        ActionCaller::LocalOwner if approved => state(
            A::Approve,
            Some(U::NotApplicable),
            "Approve",
            "This project is approved.".into(),
        ),
        ActionCaller::LocalOwner => state(
            A::Approve,
            None,
            "Approve",
            "Review the changed repositories and setup source, then approve them.".into(),
        ),
    });

    // Deletion (owner-only).
    let in_use = uses.unknown || uses.open_sessions > 0 || uses.lifecycle_uses > 0;
    actions.push(match caller {
        ActionCaller::Observer => state(A::Delete, Some(U::Observer), "Delete", observer_hint()),
        ActionCaller::Browser | ActionCaller::ApiKey => state(
            A::Delete,
            Some(U::OwnerOnly),
            "Delete",
            owner_shell(&format!("delete {quoted}")),
        ),
        ActionCaller::LocalOwner if uses.unreconciled > 0 => state(
            A::Delete,
            Some(U::UnreconciledUse),
            "Delete",
            format!("A crashed session, job or run of this project has not been cleared yet; awman keeps the project until it can prove the run has ended. Restart awman or run `awman project delete {quoted}` to check again."),
        ),
        ActionCaller::LocalOwner if in_use => state(
            A::Delete,
            Some(U::InUse),
            "Delete",
            "Close this project's sessions and wait for its jobs to finish before deleting it.".into(),
        ),
        ActionCaller::LocalOwner => state(
            A::Delete,
            None,
            "Delete",
            format!(
                "Delete the project folder `projects/{dir_name}`; its repositories and their files are not touched."
            ),
        ),
    });
    ProjectActionProjection { actions }
}

/// The projection for Default or the `+ New Project` row: nothing.
pub fn not_a_named_project() -> ProjectActionProjection {
    use ProjectManagementAction as A;
    ProjectActionProjection {
        actions: [A::OpenEditor, A::Delete]
            .into_iter()
            .map(|action| ProjectActionState {
                action,
                unavailable: Some(ProjectActionUnavailable::NotANamedProject),
                label: String::new(),
                hint: String::new(),
            })
            .collect(),
    }
}

/// `name` quoted for a shell command line, when it needs quoting.
pub(crate) fn shell_quote(name: &str) -> String {
    if !name.is_empty()
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
    {
        name.to_string()
    } else {
        format!("'{}'", name.replace('\'', "'\\''"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ProjectManagementAction as A;

    fn available(p: &ProjectActionProjection) -> Vec<A> {
        p.actions
            .iter()
            .filter(|a| a.is_available())
            .map(|a| a.action)
            .collect()
    }

    #[test]
    fn the_owner_of_an_approved_idle_project_may_edit_and_delete_but_not_approve() {
        let p = decide(
            ActionCaller::LocalOwner,
            true,
            true,
            "Shop",
            "shop",
            ProjectUseState::default(),
        );
        assert_eq!(
            available(&p),
            vec![A::OpenEditor, A::EditMetadata, A::EditConfig, A::Delete]
        );
        assert!(p.get(A::Delete).unwrap().hint.contains("projects/shop"));
        assert!(p.get(A::Delete).unwrap().hint.contains("not touched"));
    }

    #[test]
    fn a_browser_gets_owner_shell_guidance_and_no_owner_only_action() {
        let p = decide(
            ActionCaller::Browser,
            false,
            true,
            "My Shop",
            "my-shop",
            ProjectUseState::default(),
        );
        assert_eq!(available(&p), vec![A::OpenEditor]);
        for action in [A::Approve, A::Delete, A::EditConfig] {
            let s = p.get(action).unwrap();
            assert_eq!(s.unavailable, Some(ProjectActionUnavailable::OwnerOnly));
            assert!(s.hint.contains("awman project"), "{action:?}: {}", s.hint);
        }
        assert!(p.get(A::Approve).unwrap().hint.contains("'My Shop'"));
        let ready = decide(
            ActionCaller::ApiKey,
            true,
            true,
            "Shop",
            "shop",
            ProjectUseState::default(),
        );
        assert_eq!(available(&ready), vec![A::OpenEditor, A::EditMetadata]);
    }

    #[test]
    fn an_observer_may_only_read() {
        let p = decide(
            ActionCaller::Observer,
            true,
            true,
            "Shop",
            "shop",
            ProjectUseState::default(),
        );
        assert_eq!(available(&p), vec![A::OpenEditor]);
        assert_eq!(
            p.get(A::Delete).unwrap().unavailable,
            Some(ProjectActionUnavailable::Observer)
        );
    }

    #[test]
    fn an_unapproved_project_offers_review_and_approval_only() {
        let p = decide(
            ActionCaller::LocalOwner,
            false,
            true,
            "Shop",
            "shop",
            ProjectUseState::default(),
        );
        assert_eq!(available(&p), vec![A::OpenEditor, A::Approve, A::Delete]);
        assert_eq!(p.get(A::OpenEditor).unwrap().label, "Review");
        assert_eq!(
            p.get(A::EditMetadata).unwrap().unavailable,
            Some(ProjectActionUnavailable::NeedsApproval)
        );
    }

    #[test]
    fn use_and_unknown_use_block_destructive_actions() {
        let busy = ProjectUseState {
            open_sessions: 1,
            ..Default::default()
        };
        let p = decide(ActionCaller::LocalOwner, true, true, "S", "s", busy);
        assert_eq!(
            p.get(A::Delete).unwrap().unavailable,
            Some(ProjectActionUnavailable::InUse)
        );
        assert!(p.is_available(A::EditMetadata));
        let writer = ProjectUseState {
            lifecycle_uses: 1,
            writable_setup: 1,
            ..Default::default()
        };
        let p = decide(ActionCaller::LocalOwner, true, true, "S", "s", writer);
        assert!(p.is_available(A::EditMetadata));
        assert!(p.is_available(A::EditConfig));
        assert!(!p.is_available(A::Delete));
        let unknown = ProjectUseState {
            unknown: true,
            ..Default::default()
        };
        let p = decide(ActionCaller::LocalOwner, true, true, "S", "s", unknown);
        assert!(!p.is_available(A::Delete));
        let crashed = ProjectUseState {
            lifecycle_uses: 1,
            unreconciled: 1,
            ..Default::default()
        };
        let p = decide(ActionCaller::LocalOwner, true, true, "S", "s", crashed);
        assert_eq!(
            p.get(A::Delete).unwrap().unavailable,
            Some(ProjectActionUnavailable::UnreconciledUse)
        );
    }

    #[test]
    fn a_project_the_caller_cannot_fully_see_offers_nothing() {
        let p = decide(
            ActionCaller::Browser,
            true,
            false,
            "S",
            "s",
            ProjectUseState::default(),
        );
        assert!(available(&p).is_empty());
        assert!(!not_a_named_project().is_available(A::OpenEditor));
    }
}
