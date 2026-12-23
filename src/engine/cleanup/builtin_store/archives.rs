//! Scoped OCI cache cleanup, using the acquisition cache's lock and leases.

use std::path::{Path, PathBuf};

use crate::data::cleanup::{confined, *};
use crate::data::error::DataError;
use crate::data::fs::hash::sha256_hex;
use crate::data::fs::private_files::open_private_file;
use crate::data::image_build_lock::existing_lock_held;
use crate::data::oci_cache::{CacheRecord, OciCacheStore, RECORD_VERSION, STAGING_LEASE};
use crate::engine::cleanup::{producer_lock, CleanupRequest, Inventory};

use super::{failed, retain_disposition, retained, BuiltinStoreCleanup};

const CATEGORY: CleanupCategory = CleanupCategory::BuiltinOciArchive;

fn valid_stem(stem: &str) -> bool {
    crate::data::oci_identity::Digest::parse(&format!("sha256:{stem}")).is_ok()
}

struct Archive {
    identity: ResourceIdentity,
    record: CacheRecord,
    revision: String,
    bytes: ByteEstimate,
}

impl Archive {
    fn keys(&self) -> [&str; 3] {
        [
            &self.record.archive_sha256,
            self.record.identity.manifest_digest.as_str(),
            self.record.identity.config_digest.as_str(),
        ]
    }
}

fn inspect(
    store: &OciCacheStore,
    stem: &str,
    request: &CleanupRequest,
) -> Result<Option<Archive>, DataError> {
    if !valid_stem(stem) {
        return Ok(None);
    }
    let relative = PathBuf::from("images").join(format!("{stem}.tar"));
    let Some(node) = confined::inspect(store.root(), &relative, &mut request.control.data_check())?
    else {
        return Ok(None);
    };
    let meta = open_private_file(&store.archive_path(stem))?
        .metadata()
        .map_err(|e| DataError::io(store.archive_path(stem), e))?;
    let Some(record) = store.read_record(stem)? else {
        return Ok(None);
    };
    if record.version != RECORD_VERSION
        || record.archive_sha256 != stem
        || record.bytes != meta.len()
        || !matches!(record.archive_format.as_str(), "oci-layout" | "docker-save")
    {
        return Ok(None);
    }
    use std::os::unix::fs::MetadataExt;
    let encoded =
        serde_json::to_vec(&record).map_err(|_| DataError::Other("invalid cache record".into()))?;
    let revision = sha256_hex(format!(
        "{}:{}:{}:{}:{}",
        sha256_hex(encoded),
        meta.mtime(),
        meta.mtime_nsec(),
        meta.ctime(),
        meta.ctime_nsec()
    ));
    let identity =
        ResourceIdentity::confined_path(store.root(), relative, node.root_node, node.node)?;
    Ok(Some(Archive {
        identity,
        record,
        revision,
        bytes: node.estimate().shared(format!("archive:{stem}")),
    }))
}

/// A staged acquisition may still publish any archive. Do not assume the
/// contents of an in-flight or unrecognized staging entry.
pub(crate) fn staging_active(
    store: &OciCacheStore,
    check: &mut dyn FnMut() -> Result<(), DataError>,
) -> Result<bool, DataError> {
    for entry in store.inventory_dir(&store.tmp_dir())? {
        check()?;
        let path = entry.path();
        if !entry
            .file_type()
            .map_err(|e| DataError::io(&path, e))?
            .is_dir()
        {
            return Ok(true);
        }
        let lease = path.join(STAGING_LEASE);
        if !entry.file_name().to_string_lossy().starts_with("acq-")
            || std::fs::symlink_metadata(&lease).is_err()
            || existing_lock_held(&lease)?
        {
            return Ok(true);
        }
    }
    Ok(false)
}

fn disposition(archive: &Archive, store: &OciCacheStore, request: &CleanupRequest) -> Disposition {
    if existing_lock_held(&store.lease_path(&archive.record.archive_sha256)).unwrap_or(true) {
        return Disposition::retained(RetainKind::Active, "archive lease held or unreadable");
    }
    if staging_active(store, &mut request.control.data_check()).unwrap_or(true) {
        return Disposition::retained(RetainKind::Active, "pending or unknown OCI acquisition");
    }
    request
        .roots
        .reference(RootKind::OciArchive, archive.keys())
        .disposition()
}

pub(super) fn inventory(
    source: &BuiltinStoreCleanup,
    request: &CleanupRequest,
    inventory: &mut Inventory,
) -> Result<(), DataError> {
    let store = OciCacheStore::open_existing(&source.state_dir)?;
    let refs_readable = store.checked_refs(request.control.data_check()).is_ok();
    for entry in store.inventory_dir(&store.images_dir())? {
        request.control.data_check()()?;
        let path = entry.path();
        let stem = store.archive_stem(&path);
        let archive = match stem.as_deref() {
            Some(stem) => inspect(&store, stem, request).ok().flatten(),
            None => {
                // Sidecars belonging to a known archive are represented by
                // that archive. Other entries have no validated ownership.
                if path.extension().and_then(|s| s.to_str()) == Some("json")
                    && store
                        .image_stem(&path)
                        .is_some_and(|s| valid_stem(&s) && store.archive_exists(&s))
                {
                    continue;
                }
                None
            }
        };
        let candidate = match archive {
            Some(archive) => {
                let disposition = if refs_readable {
                    disposition(&archive, &store, request)
                } else {
                    Disposition::retained(
                        RetainKind::UnreadableMetadata,
                        "OCI cache reference index is incomplete",
                    )
                };
                let mut safety = SafetyFacts::new(producer_lock(CATEGORY))
                    .owned_by(OwnershipKind::StoreRecord, "verified OCI cache record")
                    .fingerprint(archive.revision.clone());
                if let Reference::Unreferenced { checked } = request
                    .roots
                    .reference(RootKind::OciArchive, archive.keys())
                {
                    safety = safety.checked(checked);
                }
                CleanupCandidate::new(
                    CATEGORY,
                    source.store.clone(),
                    archive.identity,
                    path.display().to_string(),
                    archive.bytes,
                    safety,
                    disposition,
                )
            }
            None => unknown(
                source,
                &path,
                "unrecognized, missing or damaged archive record",
            ),
        };
        inventory.candidates.push(candidate);
    }
    // Staging is deliberately never removed by clean, even if its lease is
    // unheld. An interrupted acquisition has no published archive identity.
    for entry in store.inventory_dir(&store.tmp_dir())? {
        request.control.data_check()()?;
        inventory.candidates.push(unknown(
            source,
            &entry.path(),
            "acquisition staging or unknown entry",
        ));
    }
    Ok(())
}

fn unknown(source: &BuiltinStoreCleanup, path: &Path, reason: &str) -> CleanupCandidate {
    CleanupCandidate::new(
        CATEGORY,
        source.store.clone(),
        ResourceIdentity::StoreRecord {
            key: path.display().to_string(),
            revision: None,
        },
        path.display().to_string(),
        ByteEstimate::unknown(),
        SafetyFacts::new(producer_lock(CATEGORY)),
        Disposition::retained(RetainKind::UnreadableMetadata, reason),
    )
}

pub(super) fn remove(
    source: &BuiltinStoreCleanup,
    candidate: &CleanupCandidate,
    request: &CleanupRequest,
) -> RemovalOutcome {
    let store = match OciCacheStore::open_existing(&source.state_dir) {
        Ok(store) => store,
        Err(e) => return retained(RetainKind::Changed, e.to_string()),
    };
    let Some(stem) = candidate
        .identity
        .path()
        .and_then(|path| store.archive_stem(&path))
    else {
        return retained(RetainKind::Changed, "archive identity is invalid");
    };
    if !valid_stem(&stem) {
        return retained(RetainKind::Changed, "archive identity is invalid");
    }
    if let ResourceIdentity::ConfinedPath {
        root, root_node, ..
    } = &candidate.identity
    {
        if root != store.root()
            || std::fs::symlink_metadata(root)
                .ok()
                .and_then(|meta| NodeIdentity::from_metadata(&meta))
                != *root_node
        {
            return retained(RetainKind::Changed, "OCI cache root changed");
        }
    } else {
        return retained(RetainKind::Changed, "invalid confined archive identity");
    }
    let _build = match source.build_fence(request) {
        Ok(fence) => fence,
        Err(outcome) => return outcome,
    };
    let control = request
        .control
        .with_timeout(super::super::control::DEFAULT_LOCK_WAIT);
    let _cache = match store.lock(true, control.data_check()) {
        Ok(lock) => lock,
        Err(e) => return retained(RetainKind::LockBusy, e.to_string()),
    };
    let _lease = match store.reclaim_lease(&stem) {
        Ok(Some(lease)) => lease,
        Ok(None) => return retained(RetainKind::Active, "archive acquired after preview"),
        Err(e) => return retained(RetainKind::UnreadableMetadata, e.to_string()),
    };
    let archive = match inspect(&store, &stem, request) {
        Ok(Some(archive)) => archive,
        Ok(None) if !store.archive_exists(&stem) => return RemovalOutcome::AlreadyAbsent,
        _ => {
            return retained(
                RetainKind::Changed,
                "archive metadata changed or is unreadable",
            )
        }
    };
    if archive.identity != candidate.identity
        || candidate.safety.fingerprint.as_deref() != Some(&archive.revision)
        || !source.same_root()
    {
        return retained(
            RetainKind::Changed,
            "archive identity changed since preview",
        );
    }
    if staging_active(&store, &mut request.control.data_check()).unwrap_or(true) {
        return retained(RetainKind::Active, "pending OCI acquisition");
    }
    if let Some(outcome) = source.pending_reference(&archive.keys(), request) {
        return outcome;
    }
    // The held archive lease is ours. Recheck only the authoritative roots
    // and the other producer inputs while the cache lock excludes publication.
    if let Some(outcome) = retain_disposition(
        request
            .roots
            .reference(RootKind::OciArchive, archive.keys())
            .disposition(),
    ) {
        return outcome;
    }
    let refs = match store.checked_refs(request.control.data_check()) {
        Ok(refs) => refs,
        Err(e) => return retained(RetainKind::UnreadableMetadata, e.to_string()),
    };
    // Review sidecar identities while holding the producer lock. A lost or
    // replaced sidecar is not permission to remove unknown adjacent files.
    let mut sidecars = Vec::new();
    let paths = std::iter::once(store.record_path(&stem)).chain(
        refs.into_iter()
            .filter(|(_, reference)| reference.archive_sha256 == stem)
            .map(|(path, _)| path),
    );
    for path in paths {
        let relative = path.strip_prefix(store.root()).expect("cache path");
        match confined::inspect(store.root(), relative, &mut request.control.data_check()) {
            Ok(Some(node)) => match ResourceIdentity::confined_path(
                store.root(),
                relative,
                node.root_node,
                node.node,
            ) {
                Ok(identity) => sidecars.push(identity),
                Err(e) => return retained(RetainKind::Changed, e.to_string()),
            },
            Ok(None) => return retained(RetainKind::Changed, "OCI cache sidecar disappeared"),
            Err(e) => return retained(RetainKind::Changed, e.to_string()),
        }
    }
    match confined::remove(&candidate.identity, &mut request.control.data_check()) {
        Ok(confined::ConfinedRemoval::Removed { .. }) => {
            // Lookup requires the archive, so interruption after unlink
            // leaves only safe cache misses. Preserve any unknown sidecars.
            for identity in sidecars {
                match confined::remove(&identity, &mut request.control.data_check()) {
                    Ok(
                        confined::ConfinedRemoval::Removed { .. }
                        | confined::ConfinedRemoval::AlreadyAbsent,
                    ) => {}
                    Ok(confined::ConfinedRemoval::Changed { reason }) => return failed(reason),
                    Ok(confined::ConfinedRemoval::Unsupported) => {
                        return failed(confined::UNSUPPORTED_REMOVAL)
                    }
                    Err(e) => return failed(e),
                }
            }
            store.sync_committed();
            RemovalOutcome::Deleted {
                reclaimed: Some(archive.bytes),
            }
        }
        Ok(confined::ConfinedRemoval::AlreadyAbsent) => RemovalOutcome::AlreadyAbsent,
        Ok(confined::ConfinedRemoval::Unsupported) => {
            retained(RetainKind::Unsupported, confined::UNSUPPORTED_REMOVAL)
        }
        Ok(confined::ConfinedRemoval::Changed { reason }) => retained(RetainKind::Changed, reason),
        Err(e) => failed(e),
    }
}
