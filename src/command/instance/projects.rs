//! Per-instance project grouping (WI 0045 §6.3): which projects an instance
//! shows and in what order, which one is selected, which project each tab
//! belongs to and each project's last selected tab.
//!
//! The grouping is a projection over the instance's flat tab list: tab
//! identities, order and ticking are unchanged, and nothing here depends on
//! vector indices. State belongs to one instance owner (a durable random
//! UUID holding an exclusive lease), never to a global file shared by
//! independent frontends.
use crate::data::project::ProjectErrorCode;
use std::collections::BTreeSet;
use std::fs::File;
use std::path::PathBuf;

use crate::command::error::CommandError;
use crate::command::project::ops::{entry_status, malformed_view, repo_views};
use crate::command::project::session::BindingAuthorizer;
use crate::data::config::env::EnvSnapshot;
use crate::data::fs::data_paths::DataPaths;
use crate::data::fs::private_files;
use crate::data::ids::TabId;
use crate::data::instance_snapshot::{
    MalformedProjectView, ProjectEntry, ProjectEntryStatus, ProjectsProjection,
};
use crate::data::project::{
    InstanceOwnerKey, InstanceProjectState, InstanceProjectStateStore, ProjectDiscovery, ProjectId,
    ProjectKey, ProjectMembership, ProjectStore,
};
use crate::data::session::SessionId;

/// Launch-hint index: which owner keys were used for a hint (a cwd or
/// launch context). Only an inactive, unambiguous owner is reclaimed.
#[derive(Debug, Default, serde::Serialize, serde::Deserialize)]
struct OwnerHints {
    version: u32,
    #[serde(default)]
    hints: std::collections::BTreeMap<String, Vec<String>>,
}

pub struct InstanceProjects {
    owner: InstanceOwnerKey,
    _owner_lease: Option<File>,
    state_store: InstanceProjectStateStore,
    store: ProjectStore,
    state: InstanceProjectState,
    /// False when the stored state was unreadable: it is never overwritten.
    persist: bool,
    discovery: ProjectDiscovery,
    revision: u64,
    last: Option<ProjectsProjection>,
    notices: Vec<String>,
}

fn key_of(id: Option<ProjectId>) -> String {
    id.map_or_else(|| "default".into(), |id| id.to_string())
}

/// Unique 1–2 character labels for the strip, in entry order.
pub fn abbreviations(names: &[&str]) -> Vec<String> {
    let mut taken: BTreeSet<String> = BTreeSet::new();
    let mut result = Vec::with_capacity(names.len());
    for name in names {
        let chars: Vec<char> = name.chars().filter(|c| c.is_alphanumeric()).collect();
        let words: Vec<char> = name
            .split(|c: char| !c.is_alphanumeric())
            .filter_map(|w| w.chars().next())
            .collect();
        let first = chars.first().map(|c| c.to_uppercase().collect::<String>());
        let mut candidates: Vec<String> = vec![];
        if let Some(first) = &first {
            candidates.push(first.clone());
            if words.len() > 1 {
                candidates.push(format!("{first}{}", words[1].to_lowercase()));
            }
            for c in chars.iter().skip(1) {
                candidates.push(format!("{first}{}", c.to_lowercase()));
            }
            for n in 2..=99 {
                candidates.push(format!("{}{}", first.chars().next().unwrap(), n % 10));
            }
        }
        for n in 1..=99u32 {
            candidates.push(format!("{n}"));
        }
        let chosen = candidates
            .into_iter()
            .find(|c| c.chars().count() <= 2 && !taken.contains(&c.to_lowercase()))
            .unwrap_or_else(|| "?".into());
        taken.insert(chosen.to_lowercase());
        result.push(chosen);
    }
    result
}

impl InstanceProjects {
    /// Open the project state of a new owner, or reclaim the inactive owner
    /// last used for `hint` when exactly one such owner exists.
    pub fn open_for_hint(env: &EnvSnapshot, hint: Option<&str>) -> Result<Self, CommandError> {
        let paths = DataPaths::from_env(env)?;
        let store = ProjectStore::from_env(env)?;
        #[cfg(unix)]
        if store.projects_dir().exists() {
            private_files::ensure_private_owned_home(paths.home())?;
        }
        let state_store = InstanceProjectStateStore::new(&paths);
        let hints_path = paths
            .root()
            .join("project-instance-state")
            .join("hints.json");
        let mut hints: OwnerHints = private_files::read_private_json(&hints_path)
            .ok()
            .flatten()
            .unwrap_or_default();
        let mut reclaimed = None;
        if let Some(hint) = hint {
            let inactive: Vec<(InstanceOwnerKey, File)> = hints
                .hints
                .get(hint)
                .into_iter()
                .flatten()
                .filter_map(|k| InstanceOwnerKey::parse(k).ok())
                .filter_map(|k| state_store.acquire_owner(&k).ok().map(|lease| (k, lease)))
                .collect();
            if inactive.len() == 1 {
                reclaimed = inactive.into_iter().next();
            }
        }
        let (owner, lease) = match reclaimed {
            Some((owner, lease)) => (owner, Some(lease)),
            None => {
                let owner = InstanceOwnerKey::new();
                let lease = state_store.acquire_owner(&owner).ok();
                if let Some(hint) = hint {
                    let owners = hints.hints.entry(hint.into()).or_default();
                    owners.push(owner.as_str().into());
                    // Keep the index bounded.
                    let excess = owners.len().saturating_sub(8);
                    owners.drain(..excess);
                    hints.version = 1;
                    let _ = private_files::create_private_dir(
                        hints_path.parent().expect("hints parent"),
                    )
                    .and_then(|_| {
                        private_files::write_private_json_atomic(&hints_path, &hints, || Ok(()))
                    });
                }
                (owner, lease)
            }
        };
        Ok(Self::with_owner(owner, lease, state_store, store))
    }

    /// Open (or create) the state of an explicit owner whose lease the
    /// caller holds or does not need (tests, a reconnecting primary).
    pub fn open(
        owner: InstanceOwnerKey,
        state_store: InstanceProjectStateStore,
        projects: &ProjectStore,
    ) -> Self {
        let lease = state_store.acquire_owner(&owner).ok();
        Self::with_owner(owner, lease, state_store, projects.clone())
    }

    fn with_owner(
        owner: InstanceOwnerKey,
        lease: Option<File>,
        state_store: InstanceProjectStateStore,
        store: ProjectStore,
    ) -> Self {
        let mut notices = vec![];
        let (state, persist) = match state_store.load(&owner) {
            Ok(state) => (state, lease.is_some()),
            Err(e) => {
                notices.push(format!(
                    "project organization could not be restored ({e}); changes in this session are not saved"
                ));
                (InstanceProjectState::default(), false)
            }
        };
        let mut this = Self {
            owner,
            _owner_lease: lease,
            state_store,
            store,
            state,
            persist,
            discovery: ProjectDiscovery::default(),
            revision: 0,
            last: None,
            notices,
        };
        this.discovery = this.store.discover();
        let discovered: Vec<_> = this
            .discovery
            .projects
            .iter()
            .map(|p| p.metadata.id)
            .collect();
        // Sessions are in memory: none from a previous process survive.
        if this.state.reconcile(&[], &discovered) {
            this.save();
        }
        this
    }

    pub fn owner(&self) -> &InstanceOwnerKey {
        &self.owner
    }
    pub fn store(&self) -> &ProjectStore {
        &self.store
    }
    pub fn state(&self) -> &InstanceProjectState {
        &self.state
    }
    pub fn take_notices(&mut self) -> Vec<String> {
        std::mem::take(&mut self.notices)
    }

    fn save(&mut self) {
        if !self.persist {
            return;
        }
        if let Err(e) = self.state_store.save(&self.owner, &self.state) {
            self.persist = false;
            self.notices
                .push(format!("project organization could not be saved: {e}"));
        }
    }

    /// The project a session belongs to (`Default` without membership).
    pub fn project_of(&self, session: &SessionId) -> ProjectKey {
        self.state.project_key(*session)
    }
    pub fn membership_of(&self, session: &SessionId) -> Option<&ProjectMembership> {
        self.state.membership.get(session)
    }
    pub fn selected(&self) -> ProjectKey {
        self.state.selected.into()
    }

    /// Whether any named project exists (valid, needs approval or malformed).
    pub fn sidebar_visible(&self) -> bool {
        !self.discovery.projects.is_empty()
            || !self.discovery.malformed.is_empty()
            || !self.state.open.is_empty()
    }

    /// The grouping projection over `tabs` (the flat order). `attention`
    /// counts pending dialogs and stuck state per tab.
    pub fn projection(
        &mut self,
        tabs: &[(TabId, SessionId)],
        attention: &dyn Fn(&TabId) -> u32,
        authorizer: &BindingAuthorizer<'_>,
    ) -> ProjectsProjection {
        let tab_for = |session: &SessionId| {
            tabs.iter()
                .find(|(_, s)| s == session)
                .map(|(t, _)| t.clone())
        };
        let mut entries = vec![];
        let group = |id: Option<ProjectId>| -> Vec<TabId> {
            tabs.iter()
                .filter(|(_, s)| self.state.membership.get(s).map(|m| m.project_id) == id)
                .map(|(t, _)| t.clone())
                .collect()
        };
        let last = |id: Option<ProjectId>| self.state.last_tab.get(&key_of(id)).and_then(&tab_for);
        let default_tabs = group(None);
        let default_attention = default_tabs.iter().map(attention).sum();
        entries.push(ProjectEntry::default_project(
            default_tabs,
            last(None),
            default_attention,
        ));
        for id in &self.state.open {
            let tabs_of = group(Some(*id));
            let open_tabs = tabs_of.len();
            let attention_of = tabs_of.iter().map(attention).sum();
            let last_of = last(Some(*id));
            let entry = match self
                .discovery
                .projects
                .iter()
                .find(|p| p.metadata.id == *id)
            {
                Some(record) => ProjectEntry {
                    id: Some(*id),
                    name: record.metadata.name.to_string(),
                    abbreviation: String::new(),
                    status: entry_status(record),
                    tabs: tabs_of,
                    last_tab: last_of,
                    attention: attention_of,
                    setup_source: Some(record.metadata.setup_source),
                    revision: Some(record.revision.to_string()),
                    repos: repo_views(record, authorizer),
                    actions: crate::command::project::actions::ProjectActions::for_authorizer(
                        authorizer,
                    )
                    .with_leases(self.store.leases())
                    .with_open_sessions(open_tabs)
                    .project(record),
                },
                None => ProjectEntry {
                    id: Some(*id),
                    name: format!("Unavailable project {}", id.short()),
                    abbreviation: String::new(),
                    status: ProjectEntryStatus::Unavailable {
                        code: ProjectErrorCode::ProjectUnavailable,
                        message: unavailable_diagnostic(&self.discovery, authorizer),
                    },
                    tabs: tabs_of,
                    last_tab: last_of,
                    attention: attention_of,
                    setup_source: None,
                    revision: None,
                    repos: vec![],
                    actions: Default::default(),
                },
            };
            entries.push(entry);
        }
        let names: Vec<&str> = entries.iter().map(|e| e.name.as_str()).collect();
        let labels = abbreviations(&names);
        for (entry, label) in entries.iter_mut().zip(labels) {
            entry.abbreviation = label;
        }
        let malformed: Vec<MalformedProjectView> = self
            .discovery
            .malformed
            .iter()
            .map(malformed_view)
            .collect();
        let mut projection = ProjectsProjection {
            revision: self.revision,
            sidebar_visible: self.sidebar_visible(),
            selected: self.state.selected,
            entries,
            malformed,
            // Always present; the frontend overlays live status and tabs.
            squad: Default::default(),
        };
        if self.last.as_ref().is_some_and(|last| {
            let mut previous = last.clone();
            previous.revision = projection.revision;
            previous != projection
        }) {
            self.revision += 1;
            projection.revision = self.revision;
        }
        self.last = Some(projection.clone());
        projection
    }

    /// Select a project (Default included). Returns the project's last
    /// selected tab, still open, for the frontend to focus.
    pub fn select(
        &mut self,
        key: ProjectKey,
        live: &[SessionId],
    ) -> Result<Option<SessionId>, CommandError> {
        let id: Option<ProjectId> = key.into();
        if let Some(id) = id {
            if !self.state.open.contains(&id) {
                return Err(CommandError::ProjectNotFound {
                    name: id.to_string(),
                });
            }
        }
        self.state.selected = id;
        self.save();
        Ok(self
            .state
            .last_tab
            .get(&key_of(id))
            .copied()
            .filter(|s| live.contains(s)))
    }

    /// Record a new tab; a named membership also opens its project.
    pub fn record_tab_opened(&mut self, session: SessionId, membership: Option<ProjectMembership>) {
        let id = membership.as_ref().map(|m| m.project_id);
        if let Some(m) = membership {
            self.state.known.insert(m.project_id);
            if !self.state.open.contains(&m.project_id) {
                self.state.open.push(m.project_id);
            }
            self.state.membership.insert(session, m);
        }
        self.state.last_tab.insert(key_of(id), session);
        self.save();
    }

    /// Forget a closed tab. Its project stays open, even when empty.
    pub fn record_tab_closed(&mut self, session: &SessionId) {
        self.state.membership.remove(session);
        self.state.last_tab.retain(|_, s| s != session);
        self.save();
    }

    /// Remember the focused tab as its project's last selected tab.
    pub fn record_tab_focused(&mut self, session: &SessionId) {
        let id = self.state.membership.get(session).map(|m| m.project_id);
        if self.state.last_tab.get(&key_of(id)) != Some(session) {
            self.state.last_tab.insert(key_of(id), *session);
            self.save();
        }
    }

    /// Hide a project from this instance (refused while it has tabs).
    pub fn close_project(&mut self, id: ProjectId, has_tabs: bool) -> Result<(), CommandError> {
        if has_tabs {
            return Err(CommandError::ProjectInUse {
                name: id.to_string(),
                sessions: 1,
            });
        }
        if !self.state.open.contains(&id) {
            return Err(CommandError::ProjectNotFound {
                name: id.to_string(),
            });
        }
        self.state.open.retain(|p| *p != id);
        if self.state.selected == Some(id) {
            self.state.selected = None;
        }
        self.state.last_tab.remove(&id.to_string());
        self.save();
        Ok(())
    }

    /// Reorder the open projects; `order` must be a permutation of them.
    pub fn reorder(&mut self, order: Vec<ProjectId>) -> Result<(), CommandError> {
        let current: BTreeSet<_> = self.state.open.iter().copied().collect();
        let requested: BTreeSet<_> = order.iter().copied().collect();
        if current != requested || order.len() != self.state.open.len() {
            return Err(CommandError::Project(
                crate::command::error::ProjectOpErrorData {
                    code: ProjectErrorCode::ProjectOrderInvalid,
                    message: "the new order must list exactly this instance's open projects".into(),
                },
            ));
        }
        self.state.open = order;
        self.save();
        Ok(())
    }

    /// Make a project visible in this instance (after create).
    pub fn open_project(&mut self, id: ProjectId) {
        self.state.known.insert(id);
        if !self.state.open.contains(&id) {
            self.state.open.push(id);
        }
        self.save();
    }

    /// Rediscover projects and reconcile with the live sessions. Never
    /// restarts anything. Returns whether the discovery changed.
    pub fn refresh(&mut self, live: &[SessionId]) -> bool {
        let discovery = self.store.discover();
        let changed = discovery
            .projects
            .iter()
            .map(|p| (&p.metadata, &p.revision, &p.status))
            .collect::<Vec<_>>()
            != self
                .discovery
                .projects
                .iter()
                .map(|p| (&p.metadata, &p.revision, &p.status))
                .collect::<Vec<_>>()
            || discovery.malformed.len() != self.discovery.malformed.len();
        self.discovery = discovery;
        let discovered: Vec<_> = self
            .discovery
            .projects
            .iter()
            .map(|p| p.metadata.id)
            .collect();
        // Tabs this instance opened before any membership was recorded are
        // Default; reconcile drops only sessions that no longer exist.
        if self.state.reconcile(live, &discovered) {
            self.save();
            return true;
        }
        changed
    }

    /// The discovered record of a project.
    pub fn record(&self, id: ProjectId) -> Option<&crate::data::project::ProjectRecord> {
        self.discovery.projects.iter().find(|p| p.metadata.id == id)
    }

    /// Where this owner's state is stored (diagnostics).
    pub fn state_dir(env: &EnvSnapshot) -> Result<PathBuf, CommandError> {
        Ok(DataPaths::from_env(env)?
            .root()
            .join("project-instance-state"))
    }
}

/// The repair diagnostic for an open project whose record is missing or
/// cannot be read. Malformed metadata is never treated as authority: this is
/// text only. The local owner also sees which project folders failed to load
/// and why (their errors carry host paths, so other callers do not).
fn unavailable_diagnostic(
    discovery: &crate::data::project::ProjectDiscovery,
    authorizer: &BindingAuthorizer<'_>,
) -> String {
    let mut message = String::from(
        "this project's configuration is missing or malformed. Repair or restore its config.json in the project folder (or close the project); its repositories are not affected",
    );
    if authorizer.is_local_owner() && !discovery.malformed.is_empty() {
        message.push_str(". Project folders that failed to load: ");
        let failed: Vec<String> = discovery
            .malformed
            .iter()
            .map(|m| format!("{} ({}: {})", m.dir.display(), m.error.code(), m.error))
            .collect();
        message.push_str(&failed.join("; "));
    } else if authorizer.is_local_owner() {
        message.push_str(". No project folder with this project's ID was found; run `awman project list` to see the available projects");
    }
    message
}
