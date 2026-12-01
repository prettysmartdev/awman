//! Per-instance project projection. Missing membership means Default, never a named fallback.
use super::{ProjectId, ProjectKey, ProjectMembership};
use crate::data::{
    error::DataError,
    fs::{data_paths::DataPaths, private_files},
    session::SessionId,
};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs::File,
    path::PathBuf,
};
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct InstanceOwnerKey(String);
impl InstanceOwnerKey {
    pub fn new() -> Self {
        Self(uuid::Uuid::new_v4().to_string())
    }
    pub fn parse(value: &str) -> Result<Self, DataError> {
        value
            .parse::<uuid::Uuid>()
            .map(|id| Self(id.to_string()))
            .map_err(|_| DataError::Other("invalid instance owner UUID".into()))
    }
    pub fn as_str(&self) -> &str {
        &self.0
    }
}
impl Default for InstanceOwnerKey {
    fn default() -> Self {
        Self::new()
    }
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct InstanceProjectState {
    pub version: u32,
    #[serde(default)]
    pub open: Vec<ProjectId>,
    #[serde(default)]
    pub known: BTreeSet<ProjectId>,
    #[serde(default)]
    pub selected: Option<ProjectId>,
    #[serde(default)]
    pub last_tab: BTreeMap<String, SessionId>,
    #[serde(default)]
    pub membership: BTreeMap<SessionId, ProjectMembership>,
}
impl Default for InstanceProjectState {
    fn default() -> Self {
        Self {
            version: 1,
            open: vec![],
            known: BTreeSet::new(),
            selected: None,
            last_tab: BTreeMap::new(),
            membership: BTreeMap::new(),
        }
    }
}
impl InstanceProjectState {
    pub fn project_key(&self, session: SessionId) -> ProjectKey {
        self.membership.get(&session).map(|m| m.project_id).into()
    }
    pub fn validate(&self) -> Result<(), DataError> {
        if self.version != 1 {
            return Err(DataError::Other(format!(
                "unsupported project instance state version {}",
                self.version
            )));
        }
        let unique: BTreeSet<_> = self.open.iter().copied().collect();
        if unique.len() != self.open.len() || !unique.is_subset(&self.known) {
            return Err(DataError::Other(
                "inconsistent project instance order/known set".into(),
            ));
        }
        if self.selected.is_some_and(|id| !self.open.contains(&id)) {
            return Err(DataError::Other("selected project is not open".into()));
        }
        for key in self.last_tab.keys() {
            if key != "default" && key.parse::<ProjectId>().is_err() {
                return Err(DataError::Other("invalid project last-tab key".into()));
            }
        }
        for m in self.membership.values() {
            m.validate()?;
        }
        Ok(())
    }
    pub fn reconcile(&mut self, live_sessions: &[SessionId], discovered: &[ProjectId]) -> bool {
        let before = self.clone();
        self.membership.retain(|id, _| live_sessions.contains(id));
        self.last_tab.retain(|key, id| {
            live_sessions.contains(id)
                && match self.membership.get(id) {
                    Some(m) => key == &m.project_id.to_string(),
                    None => key == "default",
                }
        });
        for id in discovered {
            if self.known.insert(*id) {
                self.open.push(*id);
            }
        }
        // Missing project IDs remain available for an explicit repair; no launch/restart occurs.
        *self != before
    }
}
#[derive(Debug, Clone)]
pub struct InstanceProjectStateStore {
    root: PathBuf,
}
impl InstanceProjectStateStore {
    pub fn new(paths: &DataPaths) -> Self {
        Self {
            root: paths.root().join("project-instance-state"),
        }
    }
    fn path(&self, owner: &InstanceOwnerKey) -> PathBuf {
        self.root.join(format!("{}.json", owner.as_str()))
    }
    /// The owner lease must be held for the frontend lifetime. Independent owners never collide.
    pub fn acquire_owner(&self, owner: &InstanceOwnerKey) -> Result<File, DataError> {
        private_files::create_private_dir(&self.root)?;
        private_files::lock_private_timeout(
            &self.root.join(format!("{}.lock", owner.as_str())),
            private_files::LockMode::Exclusive,
            std::time::Duration::ZERO,
            || Ok(()),
        )?
        .ok_or_else(|| DataError::Other("project instance owner is already active".into()))
    }
    /// Whether a live instance (one whose owner lock is held) still lists
    /// `session` as a member tab. A dead instance's leftover state is
    /// ignored. `Err` means some state could not be read, so liveness is not
    /// known (crash recovery then keeps the marker).
    pub fn session_is_live(&self, session: SessionId) -> Result<bool, DataError> {
        let entries = match std::fs::read_dir(&self.root) {
            Ok(entries) => entries,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(false),
            Err(e) => return Err(DataError::io(&self.root, e)),
        };
        for entry in entries {
            let entry = entry.map_err(|e| DataError::io(&self.root, e))?;
            let path = entry.path();
            if path.extension().and_then(|e| e.to_str()) != Some("json") {
                continue;
            }
            let Some(owner) = path
                .file_stem()
                .and_then(|s| s.to_str())
                .and_then(|s| InstanceOwnerKey::parse(s).ok())
            else {
                continue;
            };
            let state: InstanceProjectState =
                private_files::read_private_json(&path)?.unwrap_or_default();
            if !state.membership.contains_key(&session) {
                continue;
            }
            // The owner lock is held for the instance's lifetime.
            let probe = private_files::lock_private_timeout(
                &self.root.join(format!("{}.lock", owner.as_str())),
                private_files::LockMode::Exclusive,
                std::time::Duration::ZERO,
                || Ok(()),
            )?;
            if probe.is_none() {
                return Ok(true);
            }
        }
        Ok(false)
    }
    pub fn load(&self, owner: &InstanceOwnerKey) -> Result<InstanceProjectState, DataError> {
        let state: InstanceProjectState =
            private_files::read_private_json(&self.path(owner))?.unwrap_or_default();
        state.validate()?;
        Ok(state)
    }
    pub fn save(
        &self,
        owner: &InstanceOwnerKey,
        state: &InstanceProjectState,
    ) -> Result<(), DataError> {
        state.validate()?;
        private_files::create_private_dir(&self.root)?;
        // Do not replace unavailable/unsupported old state, even if the caller constructed a fresh value.
        self.load(owner)?;
        private_files::write_private_json_atomic(&self.path(owner), state, || Ok(()))
    }
}
