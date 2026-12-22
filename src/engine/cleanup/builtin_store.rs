//! Scoped builtin state and OCI cache inventory. Runtime discovery does not
//! open the SDK (opening can migrate or reconcile the catalogue).

use std::path::PathBuf;

use crate::data::cleanup::*;
use crate::data::config::builtin_runtime::BuiltinRuntimeConfig;
use crate::data::config::env::EnvSnapshot;
use crate::data::config::image_source::ImageSourceKind;
use crate::data::error::DataError;
use crate::engine::cleanup::{CleanupRequest, CleanupSource, Inventory};

#[cfg(unix)]
mod archives;
#[cfg(unix)]
mod catalogue;

pub struct BuiltinStoreCleanup {
    store: CleanupStore,
    state_dir: PathBuf,
    root_node: Option<NodeIdentity>,
    env: EnvSnapshot,
    config: BuiltinRuntimeConfig,
    configured: bool,
}

impl BuiltinStoreCleanup {
    pub const CATEGORIES: &'static [CleanupCategory] = &[
        CleanupCategory::StoppedRuntimeObject,
        CleanupCategory::BuiltinImageRegistration,
        CleanupCategory::BuiltinLayer,
        CleanupCategory::BuiltinOciArchive,
    ];

    /// Resolve the configured state spelling without creating it. The
    /// EffectiveConfig used by the command also determines builder policy.
    pub fn from_config(
        config: &crate::data::config::effective::EffectiveConfig,
    ) -> Result<Self, DataError> {
        Ok(Self::at(
            config.builtin_state_dir()?,
            config.env().clone(),
            config.builtin_runtime(),
        ))
    }

    /// A location by itself provides no trusted configuration or data home.
    /// Preserve the fail-closed construction for callers without those inputs.
    pub fn new(location: impl Into<String>) -> Self {
        let location = location.into();
        Self {
            state_dir: PathBuf::from(&location),
            store: CleanupStore::new(StoreKind::Builtin, location),
            root_node: None,
            env: EnvSnapshot::empty(),
            config: BuiltinRuntimeConfig::default(),
            configured: false,
        }
    }

    pub fn at(state_dir: PathBuf, env: EnvSnapshot, config: BuiltinRuntimeConfig) -> Self {
        #[cfg(unix)]
        let state_dir = crate::data::builtin_state::BuiltinState::existing(&state_dir)
            .map(|state| state.home)
            .unwrap_or(state_dir);
        let root_node = std::fs::symlink_metadata(&state_dir)
            .ok()
            .and_then(|meta| NodeIdentity::from_metadata(&meta))
            .filter(|node| node.kind == NodeKind::Directory);
        Self {
            store: CleanupStore::new(StoreKind::Builtin, state_dir.display().to_string()),
            state_dir,
            root_node,
            env,
            config,
            configured: true,
        }
    }

    pub fn state_dir(&self) -> &std::path::Path {
        &self.state_dir
    }

    #[cfg(unix)]
    fn same_root(&self) -> bool {
        self.root_node.is_some()
            && crate::data::builtin_state::BuiltinState::at(&self.state_dir)
                .validate_existing()
                .is_ok()
            && std::fs::symlink_metadata(&self.state_dir)
                .ok()
                .and_then(|meta| NodeIdentity::from_metadata(&meta))
                == self.root_node
    }

    #[cfg(unix)]
    fn build_fence(&self, request: &CleanupRequest) -> Result<std::fs::File, RemovalOutcome> {
        super::producers::build_fence(&self.env, request)
    }

    #[cfg(unix)]
    fn pending_reference(&self, keys: &[&str], request: &CleanupRequest) -> Option<RemovalOutcome> {
        super::producers::pending_reference(&self.env, keys, request)
    }

    #[cfg(unix)]
    fn runtime_available(&self) -> bool {
        cfg!(awman_builtin)
            && crate::engine::container::builtin::is_released_target(
                std::env::consts::OS,
                std::env::consts::ARCH,
            )
            && self.env.ambient_msb_overrides().is_empty()
            && crate::engine::container::runtime::probe_isolation_permits("builtin", &self.env)
            && (!crate::data::config::env::test_isolation_active() || self.env.test_builtin())
    }

    /// The builder reads its configured local source on every normal launch.
    /// Explicit source aliases, all content aliases and pending receipts are
    /// preserved. Runtime inventories evaluate source-only image families
    /// through `builder_source_retention` once their tags are known.
    pub fn builder_source_images(&self, request: &CleanupRequest) -> ProtectedImages {
        let mut protected = ProtectedImages::none();
        if !self.configured {
            for store in [StoreKind::Docker, StoreKind::Apple, StoreKind::Builtin] {
                protected.protect_store(store, "builtin configuration unavailable");
            }
            return protected;
        }
        let configurations = self.builder_configurations(request);
        let configs = match &configurations {
            Ok(configs) => configs.as_slice(),
            Err(_) => std::slice::from_ref(&self.config),
        };
        let mut stores = Vec::new();
        for config in configs.iter().filter(|config| config.builder_enabled()) {
            for spec in config.image_source.iter().chain(config.images.values()) {
                if let Some(store) = source_store(spec.kind()) {
                    if !stores.contains(&store) {
                        stores.push(store);
                    }
                }
            }
        }
        if let Err(reason) = &configurations {
            for store in [StoreKind::Docker, StoreKind::Apple, StoreKind::Builtin] {
                protected.protect_store(store, reason.to_string());
            }
            // Preserve positive roots for the sources that are known below,
            // and retain the other stores with the uncertainty reason.
        }
        if stores.is_empty() {
            return protected;
        }
        let mut roots = (*request.roots).clone();
        #[cfg(unix)]
        let registrations = self
            .same_root()
            .then(|| {
                crate::data::builtin_state::ImageCatalogue::new(&self.state_dir)
                    .read()
                    .ok()
                    .flatten()
            })
            .flatten();
        #[cfg(not(unix))]
        let registrations: Option<
            std::collections::BTreeMap<String, crate::data::oci_identity::InstalledImageIdentity>,
        > = None;
        if let Some(records) = &registrations {
            for (tag, record) in records {
                let keys = image_keys(tag, record);
                for key in &keys {
                    roots.add_aliases(RootKind::Image, key, keys.iter().map(String::as_str));
                }
            }
        }
        for store in stores {
            for entry in roots
                .entries()
                .iter()
                .filter(|entry| entry.kind == RootKind::Image)
            {
                let mut keys = entry.keys.clone();
                for config in configs.iter().filter(|config| config.builder_enabled()) {
                    for (tag, spec) in &config.images {
                        if entry.covers(tag) && source_store(spec.kind()) == Some(store) {
                            keys.insert(spec.reference_or(tag));
                        }
                    }
                    if let Some(spec) = &config.image_source {
                        if source_store(spec.kind()) == Some(store) {
                            keys.extend(entry.keys.iter().map(|key| spec.reference_or(key)));
                        }
                    }
                }
                for kind in [store, StoreKind::Builtin] {
                    protected.protect(kind, keys.clone(), &entry.owner);
                }
            }
            if !roots
                .reference(RootKind::Image, ["__cleanup_completeness_probe__"])
                .is_unreferenced()
                || registrations.is_none()
            {
                protected.protect_store(store, "incomplete image preparation or owner inventory");
                protected.protect_store(
                    StoreKind::Builtin,
                    "incomplete image preparation or owner inventory",
                );
            }
        }
        protected
    }

    /// The invoking repository's merged settings are not the only settings
    /// that can enable a builder. Include global settings, every registered
    /// project and its local repo settings, and known live worktree settings.
    fn builder_configurations(
        &self,
        request: &CleanupRequest,
    ) -> Result<Vec<BuiltinRuntimeConfig>, DataError> {
        use crate::data::config::{
            effective::{ConfigLayers, EffectiveConfig},
            ConfigOverrides, FlagConfig,
        };
        use crate::data::project::{BindingSource, ProjectStore};
        let load = |repo: Option<&std::path::Path>| -> Result<BuiltinRuntimeConfig, DataError> {
            let layers = ConfigLayers::load(&self.env, repo, ConfigOverrides::default())?;
            Ok(
                EffectiveConfig::resolve(layers, FlagConfig::default(), self.env.clone())?
                    .builtin_runtime(),
            )
        };
        let global = load(None)?;
        let mut configs = vec![self.config.clone(), global.clone()];
        let projects = ProjectStore::from_env(&self.env)?.discover();
        if !projects.malformed.is_empty() {
            return Err(DataError::Other(
                "project builder settings are incomplete".into(),
            ));
        }
        let mut repos = std::collections::BTreeSet::new();
        for project in projects.projects {
            request.control.data_check()()?;
            let settings = project
                .settings
                .runtime
                .and_then(|runtime| runtime.builtin)
                .unwrap_or_default();
            configs.push(settings.merged_over(&global));
            for binding in project.metadata.repos {
                match binding.source {
                    BindingSource::Local { root } => {
                        let repo = load(Some(root.as_path()))?;
                        configs.push(settings.merged_over(&repo));
                        configs.push(repo);
                        repos.insert(root);
                    }
                    BindingSource::Remote { .. } => {
                        // A remote checkout's repo-local settings are not
                        // established by project metadata alone.
                        return Err(DataError::Other(
                            "remote repository builder settings unavailable".into(),
                        ));
                    }
                }
            }
        }
        for entry in request
            .roots
            .entries()
            .iter()
            .filter(|entry| entry.kind == RootKind::Worktree)
        {
            for path in &entry.keys {
                request.control.data_check()()?;
                let path = PathBuf::from(path);
                if path.is_absolute() && repos.insert(path.clone()) {
                    configs.push(load(Some(&path))?);
                }
            }
        }
        Ok(configs)
    }
}

/// Match the exact builder root set and its original root families against
/// a runtime's actual image keys. Source-only agent images may have no
/// builtin registration yet; an owner family still protects their tags.
/// General root reference checks also protect those families.
pub fn builder_source_retention<'a>(
    request: &CleanupRequest,
    store: StoreKind,
    keys: impl IntoIterator<Item = &'a str>,
) -> Option<Retention> {
    let keys: Vec<&str> = keys.into_iter().collect();
    for entry in request
        .roots
        .entries()
        .iter()
        .filter(|entry| entry.kind == RootKind::Image)
    {
        if keys.iter().any(|key| entry.covers(key))
            && request.protected_images.images().iter().any(|protected| {
                protected.store == store
                    && protected.owner == entry.owner
                    && protected.keys.iter().any(|key| entry.covers(key))
            })
        {
            return Some(Retention::enabled_builder_source(&entry.owner));
        }
    }
    request.protected_images.retention(store, keys)
}

fn source_store(kind: ImageSourceKind) -> Option<StoreKind> {
    match kind {
        ImageSourceKind::DockerStore => Some(StoreKind::Docker),
        ImageSourceKind::AppleStore => Some(StoreKind::Apple),
        _ => None,
    }
}

fn image_keys(
    tag: &str,
    record: &crate::data::oci_identity::InstalledImageIdentity,
) -> Vec<String> {
    let mut keys = vec![
        tag.to_owned(),
        record.identity.reference.clone(),
        record.identity.config_digest.to_string(),
        record.identity.manifest_digest.to_string(),
    ];
    if let Some(spec) = &record.acquisition_source {
        keys.push(spec.reference_or(tag));
    }
    keys
}

impl CleanupSource for BuiltinStoreCleanup {
    fn store(&self) -> CleanupStore {
        self.store.clone()
    }

    fn categories(&self) -> &'static [CleanupCategory] {
        Self::CATEGORIES
    }

    fn inventory(&self, request: &CleanupRequest) -> Inventory {
        if !self.configured {
            return Inventory::unsupported(
                &self.store,
                Self::CATEGORIES,
                "builtin configuration unavailable",
            );
        }
        #[cfg(unix)]
        {
            if matches!(
                std::fs::symlink_metadata(&self.state_dir),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound
            ) {
                return Inventory::unavailable(self.store(), "no builtin state exists here");
            }
            if !self.same_root() {
                return Inventory::unavailable(
                    self.store(),
                    "builtin state directory missing, changed or unsafe",
                );
            }
            let mut inventory = Inventory::default();
            if let Err(e) = archives::inventory(self, request, &mut inventory) {
                inventory.stores.push(StoreStatus {
                    store: self.store(),
                    category: Some(CleanupCategory::BuiltinOciArchive),
                    availability: StoreAvailability::Unavailable,
                    reason: e.to_string(),
                });
            }
            if let Err(e) = catalogue::inventory(self, request, &mut inventory) {
                for category in [
                    CleanupCategory::BuiltinImageRegistration,
                    CleanupCategory::BuiltinLayer,
                    CleanupCategory::StoppedRuntimeObject,
                ] {
                    inventory.stores.push(StoreStatus {
                        store: self.store(),
                        category: Some(category),
                        availability: StoreAvailability::Unavailable,
                        reason: e.to_string(),
                    });
                }
            }
            inventory
        }
        #[cfg(not(unix))]
        Inventory::unsupported(
            &self.store,
            Self::CATEGORIES,
            "builtin runtime is unavailable on this platform",
        )
    }

    fn remove_by_identity(
        &self,
        candidate: &CleanupCandidate,
        request: &CleanupRequest,
    ) -> RemovalOutcome {
        if let Some(outcome) = super::preflight(&self.store, Self::CATEGORIES, candidate, request) {
            return outcome;
        }
        if !self.configured {
            return retained(RetainKind::Unsupported, "builtin configuration unavailable");
        }
        #[cfg(unix)]
        {
            if !self.same_root() {
                return retained(
                    RetainKind::Changed,
                    "builtin state directory missing, changed or unsafe",
                );
            }
            match candidate.category {
                CleanupCategory::BuiltinOciArchive => archives::remove(self, candidate, request),
                CleanupCategory::BuiltinImageRegistration
                | CleanupCategory::BuiltinLayer
                | CleanupCategory::StoppedRuntimeObject => {
                    catalogue::remove(self, candidate, request)
                }
                _ => retained(
                    RetainKind::NotOwned,
                    "unrecognized builtin cleanup category",
                ),
            }
        }
        #[cfg(not(unix))]
        retained(
            RetainKind::Unsupported,
            "builtin runtime is unavailable on this platform",
        )
    }
}

fn retained(kind: RetainKind, detail: impl Into<String>) -> RemovalOutcome {
    RemovalOutcome::Retained(Retention::new(kind, detail))
}

#[cfg(unix)]
fn retain_disposition(disposition: Disposition) -> Option<RemovalOutcome> {
    match disposition {
        Disposition::Eligible => None,
        Disposition::Retained { reason } => Some(RemovalOutcome::Retained(reason)),
        Disposition::Unavailable { reason } => Some(retained(RetainKind::Unsupported, reason)),
    }
}

#[cfg(unix)]
fn failed(error: impl ToString) -> RemovalOutcome {
    RemovalOutcome::Failed {
        error: error.to_string(),
    }
}

#[cfg(all(test, unix))]
mod tests;
