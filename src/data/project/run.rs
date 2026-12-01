//! Private admitted-invocation state. No environment snapshot or secret value is serialized.
use super::*;
use crate::data::{
    config::{fields, ConfigLayers, EffectiveConfig, EnvSnapshot, FlagConfig},
    error::DataError,
    fs::{data_paths, private_files},
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    sync::Arc,
};

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FrozenSecretReference {
    pub channel: String,
    pub path: String,
    pub reference: String,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FrozenEffectiveConfig {
    version: u32,
    layers: ConfigLayers,
    flags: FlagConfig,
    provenance: BTreeMap<String, crate::data::config::Layer>,
    secrets: Vec<FrozenSecretReference>,
}
impl FrozenEffectiveConfig {
    /// `secret_reference` identifies a credential provider/grant, never the credential value.
    /// Missing references fail capture rather than writing secret bytes to the run store.
    pub fn capture(
        config: &EffectiveConfig,
        secret_reference: &dyn Fn(&str, &str) -> Option<String>,
    ) -> Result<Self, DataError> {
        let mut layers = config.layers().clone();
        let mut secrets = Vec::new();
        visit_files(&mut layers, &mut |channel, file| {
            let mut doc = file.to_value();
            visit_secrets(&mut doc, "", &mut |path, value| {
                if !value.is_null() {
                    let reference = secret_reference(channel,path).ok_or_else(|| DataError::Other(format!("frozen configuration requires a credential reference for {channel}.{path}")))?;
                    secrets.push(FrozenSecretReference {
                        channel: channel.into(),
                        path: path.into(),
                        reference,
                    });
                    *value = Value::Null;
                }
                Ok(())
            })?;
            *file = serde_json::from_value(doc).map_err(|e| DataError::Other(e.to_string()))?;
            Ok(())
        })?;
        for (channel, overrides) in [("env", &mut layers.env), ("set", &mut layers.set)] {
            for (path, value) in &mut overrides.0 {
                if fields::resolve(path).is_ok_and(|r| r.key.sensitive) && !value.is_null() {
                    let reference = secret_reference(channel, path).ok_or_else(|| {
                        DataError::Other(format!(
                            "credential reference required for {channel}.{path}"
                        ))
                    })?;
                    secrets.push(FrozenSecretReference {
                        channel: channel.into(),
                        path: path.clone(),
                        reference,
                    });
                    *value = Value::Null;
                }
            }
        }
        // Freeze the resolved default process directory too, so recovery cannot relocate it via HOME.
        layers
            .global
            .runtime
            .get_or_insert_with(Default::default)
            .builtin
            .get_or_insert_with(Default::default)
            .state_dir = Some(config.builtin_state_dir()?);
        Ok(Self {
            version: 1,
            layers,
            flags: config.flags().clone(),
            provenance: config.provenance_snapshot(),
            secrets,
        })
    }
    pub fn restore(
        &self,
        env: EnvSnapshot,
        resolve_secret: &dyn Fn(&FrozenSecretReference) -> Result<Value, DataError>,
    ) -> Result<EffectiveConfig, DataError> {
        if self.version != 1 {
            return Err(DataError::Other(
                "unsupported frozen project config version".into(),
            ));
        }
        let mut layers = self.layers.clone();
        for secret in &self.secrets {
            let value = resolve_secret(secret)?;
            if secret.channel == "env" || secret.channel == "set" {
                let overrides = if secret.channel == "env" {
                    &mut layers.env
                } else {
                    &mut layers.set
                };
                let pair = overrides
                    .0
                    .iter_mut()
                    .find(|(p, _)| p == &secret.path)
                    .ok_or_else(|| DataError::Other("missing frozen credential slot".into()))?;
                pair.1 = value;
            } else {
                let mut found = false;
                visit_files(&mut layers, &mut |channel, file| {
                    if channel == secret.channel {
                        let mut doc = file.to_value();
                        crate::data::config::config_json::set_config_field(
                            &mut doc,
                            &secret.path,
                            value.clone(),
                        );
                        *file = serde_json::from_value(doc)
                            .map_err(|e| DataError::Other(e.to_string()))?;
                        found = true;
                    }
                    Ok(())
                })?;
                if !found {
                    return Err(DataError::Other(
                        "missing frozen file credential slot".into(),
                    ));
                }
            }
        }
        let config = EffectiveConfig::resolve(layers, self.flags.clone(), env)?;
        Ok(config.with_provenance_snapshot(self.provenance.clone()))
    }
    pub fn secret_references(&self) -> &[FrozenSecretReference] {
        &self.secrets
    }
}
fn visit_secrets(
    doc: &mut Value,
    path: &str,
    visit: &mut dyn FnMut(&str, &mut Value) -> Result<(), DataError>,
) -> Result<(), DataError> {
    if fields::resolve(path).is_ok_and(|r| r.key.sensitive) {
        return visit(path, doc);
    }
    if let Value::Object(object) = doc {
        for (name, value) in object {
            let child = if path.is_empty() {
                name.clone()
            } else {
                format!("{path}.{name}")
            };
            visit_secrets(value, &child, visit)?;
        }
    }
    Ok(())
}
fn visit_files(
    layers: &mut ConfigLayers,
    visit: &mut dyn FnMut(&str, &mut crate::data::config::ConfigFile) -> Result<(), DataError>,
) -> Result<(), DataError> {
    visit("global", &mut layers.global)?;
    visit("repo", &mut layers.repo)?;
    if let Some(p) = &mut layers.project {
        visit("project", &mut p.file)?;
    }
    if let Some(t) = &mut layers.task {
        visit("task", t)?;
    }
    for p in &mut layers.mounted_repos {
        visit(&format!("mounted:{}", p.binding), &mut p.file)?;
    }
    Ok(())
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ImmutableProjectImage {
    pub runtime: String,
    pub identity: String,
}
impl ImmutableProjectImage {
    pub fn is_immutable(&self) -> bool {
        !self.runtime.is_empty()
            && (self
                .identity
                .strip_prefix("sha256:")
                .is_some_and(|s| s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit()))
                || self.identity.parse::<uuid::Uuid>().is_ok())
    }
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProjectDefinitionSnapshot {
    pub bytes: Vec<u8>,
    pub sha256: String,
}
impl ProjectDefinitionSnapshot {
    pub fn new(bytes: Vec<u8>) -> Self {
        let sha256 = crate::data::fs::hash::sha256_hex(&bytes);
        Self { bytes, sha256 }
    }
    fn validate(&self) -> bool {
        self.sha256 == crate::data::fs::hash::sha256_hex(&self.bytes)
    }
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FrozenProjectMount {
    pub source: PathBuf,
    pub destination: PathBuf,
    pub read_only: bool,
}
#[derive(Debug, Clone)]
pub struct ProjectRunSnapshot {
    run_id: uuid::Uuid,
    pin: ProjectPin,
    config: FrozenEffectiveConfig,
    plan: Arc<ResolvedProjectWorkspace>,
    source_identities: BTreeMap<PathBuf, String>,
    context_identities: BTreeMap<String, String>,
    images: BTreeMap<String, ImmutableProjectImage>,
    definitions: BTreeMap<String, ProjectDefinitionSnapshot>,
    workflow: Option<ProjectDefinitionSnapshot>,
    delivery_sources: BTreeMap<PathBuf, String>,
    mounts: Vec<FrozenProjectMount>,
}
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct PersistedRun {
    version: u32,
    run_id: uuid::Uuid,
    pin: String,
    config: FrozenEffectiveConfig,
    plan: String,
    source_identities: BTreeMap<PathBuf, String>,
    context_identities: BTreeMap<String, String>,
    images: BTreeMap<String, ImmutableProjectImage>,
    definitions: BTreeMap<String, ProjectDefinitionSnapshot>,
    workflow: Option<ProjectDefinitionSnapshot>,
    delivery_sources: BTreeMap<PathBuf, String>,
    mounts: Vec<FrozenProjectMount>,
}
impl ProjectRunSnapshot {
    // Every input is part of the one sealed invocation record.
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        run_id: uuid::Uuid,
        pin: ProjectPin,
        config: FrozenEffectiveConfig,
        plan: Arc<ResolvedProjectWorkspace>,
        context_identities: BTreeMap<String, String>,
        images: BTreeMap<String, ImmutableProjectImage>,
        definitions: BTreeMap<String, ProjectDefinitionSnapshot>,
        workflow: Option<ProjectDefinitionSnapshot>,
    ) -> Result<Self, DataError> {
        pin.validate()?;
        if config.layers.project.as_ref().is_none_or(|p| {
            p.project_id != pin.project_id
                || p.revision != pin.config_revision
                || p.setup_source != pin.setup_source
        }) {
            return Err(DataError::Other(
                "frozen configuration does not match the admitted pin".into(),
            ));
        }
        if plan.project_id() != pin.project_id
            || plan.config_revision() != &pin.config_revision
            || plan.binding_set_digest() != pin.binding_set_digest()
            || plan.setup_source() != pin.setup_source
            || plan.primary().binding != pin.primary
        {
            return Err(DataError::Other("run snapshot pin/plan mismatch".into()));
        }
        let expected_cwd = super::paths::repo_guest_path(&pin.primary_binding().slug);
        let expected_cwd = pin.subdir.as_ref().map_or(expected_cwd.clone(), |subdir| {
            super::paths::guest_path_join(&expected_cwd, Path::new(subdir))
        });
        if plan.primary_cwd() != expected_cwd
            || (pin.setup_source == SetupSource::Project
                && plan
                    .setup_mount()
                    .is_none_or(|setup| setup.host_path != pin.setup_root.path()))
        {
            return Err(DataError::Other(
                "run snapshot working/setup paths differ from its pin".into(),
            ));
        }
        if images.values().any(|i| !i.is_immutable())
            || definitions.values().any(|d| !d.validate())
            || workflow.as_ref().is_some_and(|w| !w.validate())
        {
            return Err(DataError::Other("invalid immutable run resources".into()));
        }
        let mut source_identities = BTreeMap::new();
        for binding in &pin.bindings {
            source_identities.insert(
                binding.host_root.clone(),
                super::approval::folder_identity(&binding.host_root)?,
            );
        }
        for repo in plan.repos() {
            for path in std::iter::once(&repo.host_path).chain(repo.git_dirs.iter()) {
                source_identities.insert(path.clone(), super::approval::folder_identity(path)?);
            }
        }
        source_identities.insert(
            pin.setup_root.path().into(),
            super::approval::folder_identity(pin.setup_root.path())?,
        );
        Ok(Self {
            run_id,
            pin,
            config,
            plan,
            source_identities,
            context_identities,
            images,
            definitions,
            workflow,
            delivery_sources: BTreeMap::new(),
            mounts: Vec::new(),
        })
    }
    pub fn run_id(&self) -> uuid::Uuid {
        self.run_id
    }
    pub fn project_id(&self) -> ProjectId {
        self.pin.project_id
    }
    pub fn pin(&self) -> &ProjectPin {
        &self.pin
    }
    pub fn config(&self) -> &FrozenEffectiveConfig {
        &self.config
    }
    pub fn plan(&self) -> &ResolvedProjectWorkspace {
        &self.plan
    }
    pub fn mounts(&self) -> &[FrozenProjectMount] {
        &self.mounts
    }
    pub fn seal_mounts(&mut self, mounts: Vec<FrozenProjectMount>) -> Result<(), DataError> {
        for mount in &mounts {
            self.delivery_sources.insert(
                mount.source.clone(),
                super::approval::folder_identity(&mount.source)?,
            );
        }
        self.mounts = mounts;
        Ok(())
    }
    pub fn agents(&self) -> impl Iterator<Item = &str> {
        self.images.keys().map(String::as_str)
    }
    pub fn context_identities(&self) -> &BTreeMap<String, String> {
        &self.context_identities
    }
    pub fn admission_identities(&self) -> Result<admission::AdmissionIdentities, DataError> {
        Ok(admission::AdmissionIdentities {
            revision: self.pin.config_revision.to_string(),
            metadata_digest: self.pin.metadata_digest.clone(),
            bindings_digest: self.pin.binding_set_digest(),
            setup_source: self.pin.setup_source,
            setup_identity: super::approval::folder_identity(self.pin.setup_root.path())?,
        })
    }
    pub fn image_for(&self, agent: &str) -> Option<&ImmutableProjectImage> {
        self.images.get(agent)
    }
    pub fn definition_for(&self, agent: &str) -> Option<&ProjectDefinitionSnapshot> {
        self.definitions.get(agent)
    }
    /// Context directories are target-owned and prepared before sealing. This
    /// records object identity, so replacing a context root cannot redirect a run.
    pub fn capture_delivery_sources(&mut self, env: &EnvSnapshot) -> Result<(), DataError> {
        let home = data_paths::data_home(env)?;
        let mut paths = vec![
            home.join("context/global"),
            home.join("context/project")
                .join(self.project_id().to_string()),
        ];
        crate::data::context::RepoContextIdentities::from_map(&self.context_identities)?;
        paths.extend(
            self.context_identities
                .values()
                .map(|p| home.join("context").join(p)),
        );
        for path in paths {
            private_files::create_private_dir(&path)?;
            self.delivery_sources
                .insert(path.clone(), super::approval::folder_identity(&path)?);
        }
        Ok(())
    }
    /// Filesystem identity checks supplement, never replace, current command authorization.
    pub fn reverify_sources(&self) -> Result<(), DataError> {
        for (path, identity) in self
            .source_identities
            .iter()
            .chain(self.delivery_sources.iter())
        {
            if &super::approval::folder_identity(path)? != identity {
                return Err(DataError::Other(
                    "project source directory was replaced".into(),
                ));
            }
        }
        Ok(())
    }
    fn persisted(&self) -> PersistedRun {
        PersistedRun {
            version: 2,
            run_id: self.run_id,
            pin: self.pin.to_persisted(),
            config: self.config.clone(),
            plan: self.plan.to_persisted(),
            source_identities: self.source_identities.clone(),
            context_identities: self.context_identities.clone(),
            images: self.images.clone(),
            definitions: self.definitions.clone(),
            workflow: self.workflow.clone(),
            delivery_sources: self.delivery_sources.clone(),
            mounts: self.mounts.clone(),
        }
    }
}
#[derive(Debug, Clone)]
pub struct ProjectRunStore {
    root: PathBuf,
}
#[derive(Serialize, Deserialize)]
struct Checkpoint {
    version: u32,
    revision: u64,
    state: Value,
}
impl ProjectRunStore {
    pub fn from_env(env: &EnvSnapshot) -> Result<Self, DataError> {
        Ok(Self {
            root: data_paths::data_home(env)?.join("project-runs"),
        })
    }
    fn dir(&self, project: ProjectId, run: uuid::Uuid) -> PathBuf {
        self.root.join(project.to_string()).join(run.to_string())
    }
    pub fn commit(&self, snapshot: &ProjectRunSnapshot) -> Result<(), DataError> {
        let dir = self.dir(snapshot.project_id(), snapshot.run_id());
        private_files::create_private_dir(&dir)?;
        let _lock = private_files::lock_private_exclusive(&dir.join("run.lock"), || Ok(()))?;
        let path = dir.join("snapshot.json");
        if path.try_exists().map_err(|e| DataError::io(&path, e))? {
            return Err(DataError::Other(
                "project invocation snapshot is already sealed".into(),
            ));
        }
        snapshot.reverify_sources()?;
        private_files::write_private_json_atomic(&path, &snapshot.persisted(), || Ok(()))
    }
    fn locate(&self, run: uuid::Uuid) -> Result<PathBuf, DataError> {
        let entries = std::fs::read_dir(&self.root).map_err(|e| DataError::io(&self.root, e))?;
        let mut found = None;
        for entry in entries {
            let entry = entry.map_err(|e| DataError::io(&self.root, e))?;
            if entry
                .file_name()
                .to_string_lossy()
                .parse::<ProjectId>()
                .is_err()
            {
                continue;
            }
            let dir = entry.path().join(run.to_string());
            if dir.try_exists().map_err(|e| DataError::io(&dir, e))? {
                if found.is_some() {
                    return Err(DataError::Other("duplicate project invocation UUID".into()));
                }
                found = Some(dir);
            }
        }
        found.ok_or_else(|| DataError::Other("project invocation snapshot is missing".into()))
    }
    pub fn load(&self, run: uuid::Uuid) -> Result<ProjectRunSnapshot, DataError> {
        let dir = self.locate(run)?;
        let p: PersistedRun = private_files::read_private_json(&dir.join("snapshot.json"))?
            .ok_or_else(|| DataError::Other("project snapshot missing".into()))?;
        if p.version != 2 || p.run_id != run {
            return Err(DataError::Other(
                "unsupported/mismatched project snapshot".into(),
            ));
        }
        let pin = ProjectPin::from_persisted(&p.pin)?;
        if dir != self.dir(pin.project_id, run) {
            return Err(DataError::Other("project snapshot folder mismatch".into()));
        }
        let plan = Arc::new(
            ResolvedProjectWorkspace::from_persisted(&p.plan)
                .map_err(|e| DataError::Other(e.to_string()))?,
        );
        let mut snapshot = ProjectRunSnapshot::new(
            run,
            pin,
            p.config,
            plan,
            p.context_identities,
            p.images,
            p.definitions,
            p.workflow,
        )?;
        if snapshot
            .source_identities
            .keys()
            .ne(p.source_identities.keys())
        {
            return Err(DataError::Other(
                "project snapshot source identity set is incomplete".into(),
            ));
        }
        snapshot.source_identities = p.source_identities;
        snapshot.delivery_sources = p.delivery_sources;
        snapshot.mounts = p.mounts;
        snapshot.reverify_sources()?;
        Ok(snapshot)
    }
    pub fn checkpoint(
        &self,
        run: uuid::Uuid,
        expected: u64,
        state: Value,
    ) -> Result<u64, DataError> {
        let dir = self.locate(run)?;
        let _lock = private_files::lock_private_exclusive(&dir.join("run.lock"), || Ok(()))?;
        let path = dir.join("checkpoint.json");
        let previous: Option<Checkpoint> = private_files::read_private_json(&path)?;
        let actual = previous.as_ref().map_or(0, |c| c.revision);
        if previous.is_some_and(|c| c.version != 1) {
            return Err(DataError::Other("unsupported checkpoint version".into()));
        }
        if actual != expected {
            return Err(DataError::RevisionConflict {
                path,
                expected: expected.to_string(),
                actual: actual.to_string(),
            });
        }
        let revision = actual
            .checked_add(1)
            .ok_or_else(|| DataError::Other("checkpoint revision exhausted".into()))?;
        private_files::write_private_json_atomic(
            &path,
            &Checkpoint {
                version: 1,
                revision,
                state,
            },
            || Ok(()),
        )?;
        Ok(revision)
    }
}
