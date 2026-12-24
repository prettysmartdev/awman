//! Read-only image preparation references. Hashed locks with no attributable
//! owner protect the affected kind when held.

use crate::data::cleanup::root_readers::{RootCheck, RootReader, RootReading};
use crate::data::cleanup::{RootEntry, RootKind, RootSource};
use crate::data::error::DataError;
use crate::data::fs::data_paths::data_home;
use crate::data::image_build_lock::{existing_lock_held, ImageBuildLockStore};
use crate::data::image_build_state::{PendingBuiltImage, PendingBuiltImageStore};
use crate::engine::cleanup::roots::RootInputs;

pub struct ImagePreparationRoots {
    inputs: RootInputs,
}

impl ImagePreparationRoots {
    pub fn new(inputs: RootInputs) -> Self {
        Self { inputs }
    }
}

const SOURCE: RootSource = RootSource::ImagePreparations;

pub(crate) fn pending_keys(receipt: &PendingBuiltImage) -> Vec<String> {
    let mut keys = vec![
        receipt.key.reference.clone(),
        receipt.key.install_tag.clone(),
    ];
    keys.extend(receipt.identity.config_digest().map(ToString::to_string));
    keys.extend(receipt.identity.manifest_digest().map(ToString::to_string));
    keys
}

fn unknown(reading: &mut RootReading, kinds: &[RootKind], reason: impl ToString) {
    let reason = reason.to_string();
    reading
        .unknown_kinds
        .extend(kinds.iter().map(|kind| (*kind, reason.clone())));
}

impl RootReader for ImagePreparationRoots {
    fn source(&self) -> RootSource {
        SOURCE
    }

    fn read(&self, check: RootCheck<'_>) -> Result<RootReading, DataError> {
        let data = data_home(&self.inputs.env)?;
        let mut reading = RootReading::default();
        match PendingBuiltImageStore::under_data_home(data.as_path()).inventory(&mut *check) {
            Ok(receipts) => {
                if !receipts.is_empty() {
                    unknown(
                        &mut reading,
                        &[RootKind::Layer],
                        "pending image build has unresolved layer dependencies",
                    );
                }
                for receipt in receipts {
                    let keys = pending_keys(&receipt);
                    let owner = format!("pending build of {}", receipt.key.install_tag);
                    for kind in [RootKind::Image, RootKind::OciArchive] {
                        reading
                            .entries
                            .push(RootEntry::new(SOURCE, kind, keys.clone(), &owner));
                    }
                }
            }
            Err(e) => unknown(
                &mut reading,
                &[RootKind::Image, RootKind::Layer, RootKind::OciArchive],
                e,
            ),
        }
        match ImageBuildLockStore::under_data_home(data.as_path()).has_active_builds(&mut *check) {
            Ok(false) => {}
            result => unknown(
                &mut reading,
                &[RootKind::Image, RootKind::Layer, RootKind::OciArchive],
                result
                    .err()
                    .map_or_else(|| "active image build".into(), |e| e.to_string()),
            ),
        }
        #[cfg(unix)]
        if let Some(dir) = &self.inputs.builtin_state_dir {
            use crate::data::builtin_state::BuiltinState;
            match BuiltinState::existing(dir) {
                Ok(state) => {
                    read_runtime(&mut reading, &state, check);
                    read_archives(&mut reading, &state, check);
                }
                Err(DataError::Io { source, .. })
                    if source.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => unknown(
                    &mut reading,
                    &[RootKind::Image, RootKind::Layer, RootKind::OciArchive],
                    e,
                ),
            }
        }
        Ok(reading)
    }
}

#[cfg(unix)]
fn read_runtime(
    reading: &mut RootReading,
    state: &crate::data::builtin_state::BuiltinState,
    check: RootCheck<'_>,
) {
    use crate::data::builtin_state::{ImageCatalogue, RuntimeCatalogue, IMPORT_LOCK};
    let result = (|| {
        if existing_lock_held(&state.home.join(IMPORT_LOCK))? {
            return Err(DataError::Other("active builtin import".into()));
        }
        let catalogue = RuntimeCatalogue::read(state, &mut *check)?;
        if catalogue.sandboxes.iter().any(|sandbox| {
            sandbox.labels.get("awman").map(String::as_str) == Some("true")
                && sandbox
                    .labels
                    .get("awman.worker.protocol")
                    .map(String::as_str)
                    != Some(crate::data::builtin_runtime::WORKER_PROTOCOL)
        }) {
            return Err(DataError::Other(
                "incompatible builtin sandbox protocol".into(),
            ));
        }
        // A missing identity index cannot attribute registered content.
        let images = ImageCatalogue::new(&state.home).read()?.ok_or_else(|| {
            DataError::Other("builtin image identity catalogue is missing".into())
        })?;
        // Existing leases are keyed by a tag hash. Attribute known tag
        // leases, and treat any unrecognized held lease as uncertainty.
        let mut known_leases = std::collections::BTreeSet::new();
        for image in &catalogue.images {
            check()?;
            let path = state.home.join(format!(
                "image-{}.lock",
                crate::data::fs::hash::sha256_hex(&image.tag)
            ));
            let held = existing_lock_held(&path)?;
            known_leases.insert(path);
            if held || catalogue.retained_manifests.contains(&image.manifest_id) {
                let mut keys = vec![
                    image.tag.clone(),
                    image.config.clone(),
                    image.manifest.clone(),
                ];
                if let Some(record) = images.get(&image.tag) {
                    keys.extend([
                        record.identity.reference.clone(),
                        record.identity.config_digest.to_string(),
                        record.identity.manifest_digest.to_string(),
                    ]);
                }
                reading.entries.push(RootEntry::new(
                    SOURCE,
                    RootKind::Image,
                    keys,
                    "builtin sandbox, snapshot or image lease",
                ));
                if held {
                    reading.entries.push(RootEntry::new(
                        SOURCE,
                        RootKind::Layer,
                        image.layers.iter().cloned(),
                        "active builtin image lease",
                    ));
                }
            }
        }
        for layer in &catalogue.layers {
            if layer
                .manifest_ids
                .iter()
                .any(|id| catalogue.retained_manifests.contains(id))
            {
                reading.entries.push(RootEntry::new(
                    SOURCE,
                    RootKind::Layer,
                    [layer.digest.clone()],
                    "builtin sandbox or snapshot",
                ));
            }
        }
        for entry in std::fs::read_dir(&state.home).map_err(|e| DataError::io(&state.home, e))? {
            check()?;
            let path = entry.map_err(|e| DataError::io(&state.home, e))?.path();
            let name = path
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or_default();
            if name.starts_with("image-")
                && name.ends_with(".lock")
                && !known_leases.contains(&path)
                && existing_lock_held(&path)?
            {
                return Err(DataError::Other("unattributed builtin image lease".into()));
            }
        }
        Ok(())
    })();
    if let Err(e) = result {
        unknown(reading, &[RootKind::Image, RootKind::Layer], e);
    }
}

#[cfg(unix)]
fn read_archives(
    reading: &mut RootReading,
    state: &crate::data::builtin_state::BuiltinState,
    check: RootCheck<'_>,
) {
    use crate::data::oci_cache::{OciCacheStore, CACHE_DIR, STAGING_LEASE};
    let result = (|| {
        match std::fs::symlink_metadata(state.home.join(CACHE_DIR)) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(e) => return Err(DataError::io(state.home.join(CACHE_DIR), e)),
            Ok(_) => {}
        }
        let store = OciCacheStore::open_existing(&state.home)?;
        if existing_lock_held(&store.lock_path())? {
            return Err(DataError::Other("active OCI cache operation".into()));
        }
        store.checked_refs(&mut *check)?;
        for entry in store.inventory_dir(&store.leases_dir())? {
            check()?;
            let path = entry.path();
            if existing_lock_held(&path)? {
                let stem = path.file_stem().and_then(|s| s.to_str()).unwrap_or("");
                crate::data::oci_identity::Digest::parse(&format!("sha256:{stem}"))
                    .map_err(DataError::Other)?;
                reading.entries.push(RootEntry::new(
                    SOURCE,
                    RootKind::OciArchive,
                    [stem],
                    "active OCI archive lease",
                ));
            }
        }
        for entry in store.inventory_dir(&store.tmp_dir())? {
            check()?;
            let path = entry.path();
            if !entry
                .file_type()
                .map_err(|e| DataError::io(&path, e))?
                .is_dir()
                || !entry.file_name().to_string_lossy().starts_with("acq-")
                || std::fs::symlink_metadata(path.join(STAGING_LEASE)).is_err()
                || existing_lock_held(&path.join(STAGING_LEASE))?
            {
                return Err(DataError::Other(
                    "pending or unknown OCI acquisition staging".into(),
                ));
            }
        }
        Ok(())
    })();
    if let Err(e) = result {
        unknown(reading, &[RootKind::OciArchive], e);
    }
}
