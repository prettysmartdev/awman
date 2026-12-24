//! Reachability and scoped catalogue removal. The SDK's named non-force
//! removal performs the manifest/layer transaction and journaled unlink.

use std::collections::{BTreeMap, BTreeSet};

use crate::data::builtin_state::{
    BuiltinState, ImageCatalogue, RuntimeCatalogue, RuntimeImage, RuntimeLayer, RuntimeSandbox,
    CATALOG_LOCK, IMPORT_LOCK,
};
use crate::data::cleanup::*;
use crate::data::error::DataError;
use crate::data::fs::hash::sha256_hex;
use crate::data::image_build_lock::existing_lock_held;
use crate::data::image_inputs::REPO_LABEL;
use crate::data::oci_identity::InstalledImageIdentity;
use crate::engine::cleanup::{producer_lock, CleanupRequest, Inventory};

use super::{failed, image_keys, retain_disposition, retained, BuiltinStoreCleanup};

const IMAGE: CleanupCategory = CleanupCategory::BuiltinImageRegistration;
const LAYER: CleanupCategory = CleanupCategory::BuiltinLayer;
const SANDBOX: CleanupCategory = CleanupCategory::StoppedRuntimeObject;

type Registrations = BTreeMap<String, InstalledImageIdentity>;

struct View {
    registered: Registrations,
    runtime: RuntimeCatalogue,
}

impl View {
    fn read(source: &BuiltinStoreCleanup, request: &CleanupRequest) -> Result<Self, DataError> {
        let runtime = RuntimeCatalogue::read(
            &BuiltinState::at(&source.state_dir),
            request.control.data_check(),
        )?;
        let registered = ImageCatalogue::new(&source.state_dir)
            .read()?
            .ok_or_else(|| {
                DataError::Other("builtin image identity catalogue is missing".into())
            })?;
        Ok(Self {
            registered,
            runtime,
        })
    }

    fn image(&self, tag: &str) -> Option<&RuntimeImage> {
        self.runtime.images.iter().find(|image| image.tag == tag)
    }

    fn roots(&self, request: &CleanupRequest) -> ReferenceRoots {
        let mut roots = (*request.roots).clone();
        for (tag, record) in &self.registered {
            let keys = self.keys(tag, record);
            for key in &keys {
                roots.add_aliases(RootKind::Image, key, keys.iter().map(String::as_str));
            }
        }
        roots
    }

    fn keys(&self, tag: &str, record: &InstalledImageIdentity) -> Vec<String> {
        let mut keys = image_keys(tag, record);
        if let Some(image) = self.image(tag) {
            keys.extend([image.config.clone(), image.manifest.clone()]);
        }
        keys
    }
}

fn fingerprint(record: &InstalledImageIdentity, image: Option<&RuntimeImage>) -> String {
    let encoded = serde_json::to_vec(record).expect("typed catalogue identity");
    sha256_hex(format!(
        "{}:{}",
        sha256_hex(encoded),
        image.map_or("absent", |image| &image.revision)
    ))
}

fn reviewed_revision(
    source: &BuiltinStoreCleanup,
    record: &InstalledImageIdentity,
    image: Option<&RuntimeImage>,
    request: &CleanupRequest,
) -> Result<String, DataError> {
    let revision = fingerprint(record, image);
    #[cfg(awman_builtin)]
    if let Some(image) = image {
        let state = BuiltinState::at(&source.state_dir);
        for dir in [
            "cache/layers",
            "cache/fsmeta",
            "cache/vmdk",
            "cache/manifests",
            "cache/flat/refs",
            "cache/flat/blobs",
            "cache/flat/locks",
            "cache/tmp",
            "cache/.image-deletions",
            "snapshots",
            "db",
        ] {
            state.validate_storage_parent(std::path::Path::new(dir))?;
        }
        let mut identities = Vec::new();
        let paths = crate::engine::container::builtin::cleanup_image_paths(image)
            .map_err(|e| DataError::Other(e.to_string()))?;
        for path in paths {
            request.control.data_check()()?;
            let node =
                confined::inspect(&source.state_dir, &path, &mut request.control.data_check())?;
            identities.push((path, node.map(|node| (node.root_node, node.node))));
        }
        return Ok(sha256_hex(format!("{revision}:{identities:?}")));
    }
    let _ = (source, request);
    Ok(revision)
}

fn owner_absence(source: &BuiltinStoreCleanup, record: &InstalledImageIdentity) -> Disposition {
    crate::engine::cleanup::producers::owner_absence(
        &source.env,
        record.labels.get(REPO_LABEL).map(String::as_str),
    )
}

fn image_disposition(
    source: &BuiltinStoreCleanup,
    view: &View,
    roots: &ReferenceRoots,
    tag: &str,
    record: &InstalledImageIdentity,
    request: &CleanupRequest,
    probe_lease: bool,
) -> Disposition {
    let keys = view.keys(tag, record);
    if let Some(reason) = super::builder_source_retention(
        request,
        StoreKind::Builtin,
        keys.iter().map(String::as_str),
    ) {
        return Disposition::Retained { reason };
    }
    if !tag.starts_with("awman-") {
        return Disposition::retained(
            RetainKind::NotOwned,
            "unrecognized builtin registration name",
        );
    }
    let reference = roots.reference(RootKind::Image, keys.iter().map(String::as_str));
    if !reference.is_unreferenced() {
        return reference.disposition();
    }
    if let Some(image) = view.image(tag) {
        // An interrupted import or externally retargeted tag can leave the
        // awman record describing the previous SDK generation.
        if image.config != record.identity.config_digest.as_str() {
            return Disposition::retained(
                RetainKind::Changed,
                "runtime image differs from the awman registration",
            );
        }
        if view.runtime.retained_manifests.contains(&image.manifest_id) {
            return Disposition::retained(
                RetainKind::Referenced,
                "builtin sandbox or snapshot references this manifest",
            );
        }
        for layer in &image.layers {
            let reference = roots.reference(RootKind::Layer, [layer.as_str()]);
            if !reference.is_unreferenced() {
                return reference.disposition();
            }
        }
        if !source.runtime_available() {
            return Disposition::retained(
                RetainKind::Unsupported,
                "builtin SDK unavailable for scoped image removal",
            );
        }
    }
    if probe_lease {
        let lock = source
            .state_dir
            .join(format!("image-{}.lock", sha256_hex(tag)));
        if existing_lock_held(&lock).unwrap_or(true) {
            return Disposition::retained(RetainKind::Active, "image lease held or unreadable");
        }
    }
    owner_absence(source, record)
}

fn layer_disposition(
    layer: &RuntimeLayer,
    roots: &ReferenceRoots,
    retained_manifests: &BTreeSet<i64>,
    eligible_manifests: &BTreeSet<i64>,
) -> Disposition {
    let reference = roots.reference(RootKind::Layer, [&*layer.digest]);
    if !reference.is_unreferenced() {
        return reference.disposition();
    }
    if layer
        .manifest_ids
        .iter()
        .any(|id| retained_manifests.contains(id) || !eligible_manifests.contains(id))
    {
        return Disposition::retained(
            RetainKind::Referenced,
            "layer reachable from retained builtin manifest",
        );
    }
    Disposition::Eligible
}

fn sandbox_disposition(sandbox: &RuntimeSandbox, request: &CleanupRequest) -> Disposition {
    let labels = &sandbox.labels;
    let name = labels.get("awman.name").map(String::as_str).unwrap_or("");
    let expected = format!("aw{}", &sha256_hex(name)[..14]);
    if labels.get("awman").map(String::as_str) != Some("true")
        || labels.get("awman.owner.token").is_none_or(String::is_empty)
        || name.is_empty()
        || sandbox.name != expected
    {
        return Disposition::retained(
            RetainKind::NotOwned,
            "sandbox ownership cannot be established",
        );
    }
    if labels.get("awman.worker.protocol").map(String::as_str)
        != Some(crate::data::builtin_runtime::WORKER_PROTOCOL)
    {
        return Disposition::retained(
            RetainKind::UnreadableMetadata,
            "incompatible builtin worker protocol",
        );
    }
    if !matches!(sandbox.status.as_str(), "Stopped" | "Crashed") {
        return Disposition::retained(
            RetainKind::Active,
            format!("sandbox state {}", sandbox.status),
        );
    }
    if let Some(session) = labels.get("awman.session") {
        let reference = request
            .roots
            .reference(RootKind::ApiSession, [session.as_str()]);
        if !reference.is_unreferenced() {
            return reference.disposition();
        }
    }
    let stable = format!("local:{}", sandbox.id);
    let mut keys = vec![stable.as_str(), sandbox.name.as_str(), name];
    keys.extend(labels.get("awman.profile-execution").map(String::as_str));
    request
        .roots
        .reference(RootKind::RuntimeObject, keys)
        .disposition()
}

pub(super) fn inventory(
    source: &BuiltinStoreCleanup,
    request: &CleanupRequest,
    inventory: &mut Inventory,
) -> Result<(), DataError> {
    let runtime = RuntimeCatalogue::read(
        &BuiltinState::at(&source.state_dir),
        request.control.data_check(),
    )?;
    inventory_sandboxes(source, request, inventory, &runtime)?;
    let (registered, missing) = match ImageCatalogue::new(&source.state_dir).read() {
        Ok(Some(registered)) => (registered, None),
        result => {
            let reason = result.err().map_or_else(
                || "builtin image identity catalogue is missing".into(),
                |e| e.to_string(),
            );
            for category in [IMAGE, LAYER] {
                inventory.stores.push(StoreStatus {
                    store: source.store.clone(),
                    category: Some(category),
                    availability: StoreAvailability::Unavailable,
                    reason: reason.clone(),
                });
            }
            (BTreeMap::new(), Some(reason))
        }
    };
    let view = View {
        runtime,
        registered,
    };
    let mut roots = view.roots(request);
    if let Some(reason) = missing {
        roots.record_unknown_kind(RootSource::ImagePreparations, RootKind::Image, &reason);
        roots.record_unknown_kind(RootSource::ImagePreparations, RootKind::Layer, &reason);
    }
    let mut eligible_manifests = BTreeSet::new();
    let mut retained_manifests = view.runtime.retained_manifests.clone();
    for (tag, record) in &view.registered {
        request.control.data_check()()?;
        let image = view.image(tag);
        let mut disposition = image_disposition(source, &view, &roots, tag, record, request, true);
        let revision = match reviewed_revision(source, record, image, request) {
            Ok(revision) => revision,
            Err(e) => {
                disposition = Disposition::retained(RetainKind::UnreadableMetadata, e.to_string());
                fingerprint(record, image)
            }
        };
        if let Some(image) = image {
            if disposition.is_eligible() {
                eligible_manifests.insert(image.manifest_id);
            } else {
                retained_manifests.insert(image.manifest_id);
            }
        }
        let mut facts = SafetyFacts::new(producer_lock(IMAGE))
            .owned_by(OwnershipKind::StoreRecord, "awman image identity catalogue")
            .fingerprint(revision.clone());
        let keys = view.keys(tag, record);
        if let Reference::Unreferenced { checked } =
            roots.reference(RootKind::Image, keys.iter().map(String::as_str))
        {
            facts = facts.checked(checked);
        }
        let logical = record.size_bytes;
        let bytes = if image.is_none() {
            ByteEstimate::exact(0)
        } else if logical == 0 {
            ByteEstimate::unknown()
        } else {
            ByteEstimate::logical_only(logical).shared(record.identity.manifest_digest.to_string())
        };
        inventory.candidates.push(CleanupCandidate::new(
            IMAGE,
            source.store.clone(),
            ResourceIdentity::StoreRecord {
                key: tag.clone(),
                revision: Some(revision),
            },
            tag,
            bytes,
            facts,
            disposition,
        ));
    }
    // Runtime-owned content without awman attribution cannot be cleaned.
    for image in &view.runtime.images {
        if !view.registered.contains_key(&image.tag) {
            retained_manifests.insert(image.manifest_id);
            inventory.candidates.push(CleanupCandidate::new(
                IMAGE,
                source.store.clone(),
                ResourceIdentity::StoreRecord {
                    key: image.tag.clone(),
                    revision: Some(image.revision.clone()),
                },
                &image.tag,
                ByteEstimate::unknown(),
                SafetyFacts::new(producer_lock(IMAGE)),
                Disposition::retained(RetainKind::NotOwned, "missing awman image attribution"),
            ));
        }
    }
    for layer in &view.runtime.layers {
        request.control.data_check()()?;
        let mut disposition =
            layer_disposition(layer, &roots, &retained_manifests, &eligible_manifests);
        let mut identity = ResourceIdentity::StoreRecord {
            key: layer.digest.clone(),
            revision: Some(layer.revision()),
        };
        let mut bytes = layer
            .bytes
            .map_or_else(ByteEstimate::unknown, ByteEstimate::logical_only);
        let relative = layer.relative_path()?;
        match confined::inspect(
            &source.state_dir,
            &relative,
            &mut request.control.data_check(),
        ) {
            Ok(Some(node)) if node.node.is_some_and(|node| node.kind == NodeKind::File) => {
                identity = ResourceIdentity::confined_path(
                    &source.state_dir,
                    relative,
                    node.root_node,
                    node.node,
                )?;
                bytes = node.estimate();
            }
            Ok(None) => bytes = ByteEstimate::exact(0),
            _ => {
                disposition = Disposition::retained(
                    RetainKind::UnreadableMetadata,
                    "layer path is unsafe or unreadable",
                )
            }
        }
        if disposition.is_eligible() && !source.runtime_available() {
            disposition =
                Disposition::retained(RetainKind::Unsupported, "SDK storage lease unavailable");
        }
        inventory.candidates.push(CleanupCandidate::new(
            LAYER,
            source.store.clone(),
            identity,
            &layer.digest,
            bytes.shared(&layer.digest),
            SafetyFacts::new(producer_lock(LAYER))
                .owned_by(OwnershipKind::StoreRecord, "builtin layer catalogue")
                .fingerprint(layer.revision()),
            disposition,
        ));
    }
    Ok(())
}

fn sandbox_facts(
    source: &BuiltinStoreCleanup,
    sandbox: &RuntimeSandbox,
    request: &CleanupRequest,
) -> Result<(String, ByteEstimate), DataError> {
    if !sandbox
        .name
        .strip_prefix("aw")
        .is_some_and(|hex| hex.len() == 14 && hex.bytes().all(|b| b.is_ascii_hexdigit()))
    {
        return Err(DataError::Other(
            "invalid builtin sandbox path identity".into(),
        ));
    }
    let relative = std::path::Path::new("sandboxes").join(&sandbox.name);
    let node = confined::inspect(
        &source.state_dir,
        &relative,
        &mut request.control.data_check(),
    )?;
    let revision = sha256_hex(format!(
        "{}:{:?}",
        sandbox.revision,
        node.as_ref().map(|node| (node.root_node, node.node))
    ));
    let bytes = node.map_or_else(|| ByteEstimate::exact(0), |node| node.estimate());
    Ok((revision, bytes))
}

fn inventory_sandboxes(
    source: &BuiltinStoreCleanup,
    request: &CleanupRequest,
    inventory: &mut Inventory,
    runtime: &RuntimeCatalogue,
) -> Result<(), DataError> {
    for sandbox in &runtime.sandboxes {
        request.control.data_check()()?;
        if sandbox.labels.get("awman").map(String::as_str) != Some("true") {
            continue;
        }
        let mut disposition = sandbox_disposition(sandbox, request);
        let (revision, bytes) = match sandbox_facts(source, sandbox, request) {
            Ok(facts) => facts,
            Err(e) => {
                disposition = Disposition::retained(RetainKind::UnreadableMetadata, e.to_string());
                (sandbox.revision.clone(), ByteEstimate::unknown())
            }
        };
        if disposition.is_eligible() && !source.runtime_available() {
            disposition = Disposition::retained(
                RetainKind::Unsupported,
                "builtin SDK unavailable for scoped sandbox removal",
            );
        }
        inventory.candidates.push(CleanupCandidate::new(
            SANDBOX,
            source.store.clone(),
            ResourceIdentity::RuntimeObject {
                id: format!("local:{}", sandbox.id),
                name: Some(sandbox.name.clone()),
                digest: None,
            },
            sandbox.labels.get("awman.name").unwrap_or(&sandbox.name),
            bytes,
            SafetyFacts::new(producer_lock(SANDBOX))
                .owned_by(OwnershipKind::Label, "awman builtin ownership labels")
                .fingerprint(revision)
                .observed(&sandbox.status),
            disposition,
        ));
    }
    Ok(())
}

pub(super) fn remove(
    source: &BuiltinStoreCleanup,
    candidate: &CleanupCandidate,
    request: &CleanupRequest,
) -> RemovalOutcome {
    if candidate.category == SANDBOX {
        return remove_sandbox(source, candidate, request);
    }
    let key = match &candidate.identity {
        ResourceIdentity::StoreRecord { key, .. } => key.as_str(),
        ResourceIdentity::ConfinedPath { .. } if candidate.category == LAYER => &candidate.label,
        _ => return retained(RetainKind::Changed, "invalid catalogue identity"),
    };
    let _build = match source.build_fence(request) {
        Ok(fence) => fence,
        Err(outcome) => return outcome,
    };
    let state = BuiltinState::at(&source.state_dir);
    let wait = super::super::control::DEFAULT_LOCK_WAIT;
    let _import =
        match state.lock_controlled(IMPORT_LOCK, wait, false, request.control.data_check()) {
            Ok(lock) => lock,
            Err(e) => return retained(RetainKind::LockBusy, e.to_string()),
        };
    let _leases = if candidate.category == LAYER {
        state.lock_image_leases()
    } else {
        state.image_lease(key, true).map(|lease| vec![lease])
    };
    let _leases = match _leases {
        Ok(leases) => leases,
        Err(e) => return retained(RetainKind::LockBusy, e.to_string()),
    };
    let _catalogue =
        match state.lock_controlled(CATALOG_LOCK, wait, false, request.control.data_check()) {
            Ok(lock) => lock,
            Err(e) => return retained(RetainKind::LockBusy, e.to_string()),
        };
    if !source.same_root() {
        return retained(RetainKind::Changed, "builtin state root changed");
    }
    let view = match View::read(source, request) {
        Ok(view) => view,
        Err(e) => return retained(RetainKind::UnreadableMetadata, e.to_string()),
    };
    if candidate.category == LAYER {
        // Scoped registration removal may already have released this
        // layer. Never credit a second deletion, or invoke SDK prune.
        let Some(layer) = view.runtime.layers.iter().find(|layer| layer.digest == key) else {
            return RemovalOutcome::AlreadyAbsent;
        };
        if !layer.manifest_ids.is_empty() {
            return retained(
                RetainKind::Referenced,
                "layer still has builtin manifest references",
            );
        }
        if candidate.safety.fingerprint.as_deref() != Some(&layer.revision()) {
            return retained(RetainKind::Changed, "layer record changed");
        }
        if let Some(outcome) = retain_disposition(
            request
                .roots
                .reference(RootKind::Layer, [key])
                .disposition(),
        ) {
            return outcome;
        }
        let receipts = crate::data::fs::data_paths::data_home(&source.env).and_then(|home| {
            crate::data::image_build_state::PendingBuiltImageStore::under_data_home(home.as_path())
                .inventory(request.control.data_check())
        });
        if !matches!(receipts, Ok(ref receipts) if receipts.is_empty()) {
            return retained(
                RetainKind::Active,
                "pending or unreadable image preparation",
            );
        }
        let relative = match layer.relative_path() {
            Ok(path) => path,
            Err(e) => return retained(RetainKind::Changed, e.to_string()),
        };
        let payload = match confined::inspect(
            &source.state_dir,
            &relative,
            &mut request.control.data_check(),
        ) {
            Ok(Some(node)) => {
                let current = ResourceIdentity::confined_path(
                    &source.state_dir,
                    relative,
                    node.root_node,
                    node.node,
                );
                if current.as_ref().ok() != Some(&candidate.identity) {
                    return retained(RetainKind::Changed, "layer payload changed");
                }
                Some(&candidate.identity)
            }
            Ok(None) => None,
            Err(e) => return retained(RetainKind::Changed, e.to_string()),
        };
        if !source.runtime_available() {
            return retained(RetainKind::Unsupported, "SDK storage lease unavailable");
        }
        #[cfg(awman_builtin)]
        return crate::engine::container::builtin::cleanup_layer(&state, layer, payload, request);
        #[cfg(not(awman_builtin))]
        {
            let _ = payload;
            return retained(RetainKind::Unsupported, "SDK storage lease unavailable");
        }
    }
    let Some(record) = view.registered.get(key) else {
        return if view.image(key).is_none() {
            RemovalOutcome::AlreadyAbsent
        } else {
            retained(
                RetainKind::Changed,
                "image attribution disappeared but runtime tag remains",
            )
        };
    };
    let image = view.image(key);
    let current_revision = match reviewed_revision(source, record, image, request) {
        Ok(revision) => revision,
        Err(e) => return retained(RetainKind::Changed, e.to_string()),
    };
    if !matches!(&candidate.identity, ResourceIdentity::StoreRecord { revision: Some(revision), .. } if revision == &current_revision)
        || candidate.safety.fingerprint.as_deref() != Some(&current_revision)
    {
        return retained(
            RetainKind::Changed,
            "builtin registration changed since preview",
        );
    }
    let keys = view.keys(key, record);
    if let Some(outcome) = source.pending_reference(
        &keys.iter().map(String::as_str).collect::<Vec<_>>(),
        request,
    ) {
        return outcome;
    }
    if let Some(outcome) = retain_disposition(image_disposition(
        source,
        &view,
        &view.roots(request),
        key,
        record,
        request,
        false,
    )) {
        return outcome;
    }
    if let Err(e) = request.control.check() {
        return retained(RetainKind::Other, e.to_string());
    }
    if let Some(image) = image {
        #[cfg(awman_builtin)]
        {
            if let Err(outcome) =
                crate::engine::container::builtin::cleanup_image(&source.state_dir, image)
            {
                return outcome;
            }
        }
        #[cfg(not(awman_builtin))]
        {
            let _ = image;
            return retained(RetainKind::Unsupported, "builtin SDK unavailable");
        }
    }
    // The SDK transaction comes first. If interrupted after it commits, the
    // old attribution is still present with no runtime reference. A later
    // cleanup can remove that exact stale record.
    let reviewed_records = view.registered;
    let mut records = reviewed_records.clone();
    records.remove(key);
    let catalogue = ImageCatalogue::new(&source.state_dir);
    match catalogue.save(&records, || {
        if !source.same_root() || catalogue.read()?.as_ref() != Some(&reviewed_records) {
            return Err(DataError::Other(
                "builtin attribution catalogue changed before publication".into(),
            ));
        }
        Ok(())
    }) {
        Ok(()) => RemovalOutcome::Deleted { reclaimed: None },
        Err(e) => failed(e),
    }
}

fn remove_sandbox(
    source: &BuiltinStoreCleanup,
    candidate: &CleanupCandidate,
    request: &CleanupRequest,
) -> RemovalOutcome {
    let ResourceIdentity::RuntimeObject {
        id,
        name: Some(name),
        ..
    } = &candidate.identity
    else {
        return retained(RetainKind::Changed, "invalid sandbox identity");
    };
    let state = BuiltinState::at(&source.state_dir);
    let catalogue = match RuntimeCatalogue::read(&state, request.control.data_check()) {
        Ok(catalogue) => catalogue,
        Err(e) => return retained(RetainKind::UnreadableMetadata, e.to_string()),
    };
    let Some(sandbox) = catalogue
        .sandboxes
        .iter()
        .find(|sandbox| &format!("local:{}", sandbox.id) == id)
    else {
        return if catalogue
            .sandboxes
            .iter()
            .any(|sandbox| &sandbox.name == name)
        {
            retained(RetainKind::Changed, "sandbox name was reused")
        } else {
            RemovalOutcome::AlreadyAbsent
        };
    };
    let (revision, _) = match sandbox_facts(source, sandbox, request) {
        Ok(facts) => facts,
        Err(e) => return retained(RetainKind::Changed, e.to_string()),
    };
    if &sandbox.name != name || candidate.safety.fingerprint.as_deref() != Some(&revision) {
        return retained(RetainKind::Changed, "sandbox changed since preview");
    }
    if let Some(outcome) = retain_disposition(sandbox_disposition(sandbox, request)) {
        return outcome;
    }
    if !source.same_root() || !source.runtime_available() {
        return retained(
            RetainKind::Unsupported,
            "builtin state changed or SDK unavailable",
        );
    }
    #[cfg(awman_builtin)]
    return crate::engine::container::builtin::cleanup_sandbox(&source.state_dir, sandbox);
    #[cfg(not(awman_builtin))]
    retained(RetainKind::Unsupported, "builtin SDK unavailable")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::data::builtin_state::LayerRetirement;
    use crate::data::config::env::EnvSnapshot;
    use crate::data::oci_identity::{Digest, ImageIdentity, OciPlatform};
    use crate::engine::cleanup::CleanupControl;
    use std::sync::Arc;

    #[test]
    fn shared_layer_survives_other_tags_and_orphan_retirement_rechecks_edges() {
        let sandbox = awman_test_support::TestSandbox::new();
        let state = BuiltinState::resolve(&sandbox.root().join("state"), |_| Ok(())).unwrap();
        state
            .check_runtime_marker(crate::data::builtin_runtime::WORKER_PROTOCOL)
            .unwrap();
        let db = state.home.join("db/msb.db");
        let connection = rusqlite::Connection::open(&db).unwrap();
        // Minimal projection of the pinned runtime's tables. The production
        // read and orphan-only removal use these exact records.
        connection.execute_batch("
            CREATE TABLE image_ref (id INTEGER PRIMARY KEY, reference TEXT, manifest_id INTEGER, created_at TEXT, updated_at TEXT);
            CREATE TABLE manifest (id INTEGER PRIMARY KEY, digest TEXT);
            CREATE TABLE config (manifest_id INTEGER, digest TEXT);
            CREATE TABLE layer (id INTEGER PRIMARY KEY, diff_id TEXT, erofs_size_bytes INTEGER);
            CREATE TABLE manifest_layer (id INTEGER PRIMARY KEY, manifest_id INTEGER, layer_id INTEGER);
            CREATE TABLE sandbox_rootfs (manifest_id INTEGER);
            CREATE TABLE snapshot_index (image_manifest_digest TEXT);
            CREATE TABLE sandbox (id INTEGER, name TEXT, status TEXT, config TEXT, created_at TEXT, updated_at TEXT);
            INSERT INTO image_ref VALUES (1, 'awman-one:latest', 1, NULL, NULL),
                (2, 'awman-alias:latest', 1, NULL, NULL),
                (3, 'awman-two:latest', 2, NULL, NULL);
            INSERT INTO manifest_layer VALUES (1, 1, 1), (2, 2, 1);
        ").unwrap();
        let first = format!("sha256:{}", "a".repeat(64));
        let second = format!("sha256:{}", "b".repeat(64));
        let config = format!("sha256:{}", "c".repeat(64));
        let layer_digest = format!("sha256:{}", "d".repeat(64));
        connection
            .execute(
                "INSERT INTO manifest VALUES (1, ?1), (2, ?2)",
                [&first, &second],
            )
            .unwrap();
        connection
            .execute("INSERT INTO config VALUES (1, ?1), (2, ?1)", [&config])
            .unwrap();
        connection
            .execute("INSERT INTO layer VALUES (1, ?1, 4096)", [&layer_digest])
            .unwrap();
        let view = RuntimeCatalogue::read(&state, || Ok(())).unwrap();
        assert_eq!(view.images.len(), 3);
        assert!(view
            .images
            .iter()
            .all(|image| image.layers.contains(&layer_digest)));
        let layer = &view.layers[0];
        assert_eq!(layer.manifest_ids, BTreeSet::from([1, 2]));
        let mut roots = ReferenceRoots::default();
        for source in RootSource::ALL {
            roots.record_complete(source, Vec::new());
        }
        assert!(
            !layer_disposition(layer, &roots, &BTreeSet::from([2]), &BTreeSet::from([1]))
                .is_eligible()
        );
        assert!(
            layer_disposition(layer, &roots, &BTreeSet::new(), &BTreeSet::from([1, 2]))
                .is_eligible()
        );
        let relative = layer.relative_path().unwrap();
        let path = state.home.join(&relative);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, b"layer bytes").unwrap();
        let node = confined::inspect(&state.home, &relative, &mut || Ok(()))
            .unwrap()
            .unwrap();
        let identity =
            ResourceIdentity::confined_path(&state.home, &relative, node.root_node, node.node)
                .unwrap();
        let _import = state.import_lock().unwrap();
        let _images = state.lock_image_leases().unwrap();
        let _catalogue = state.lock().unwrap();
        // Private equivalent of the SDK storage-entry lock. No VM SDK,
        // host agent, production catalogue or developer HOME is involved.
        let lease_dir = path.parent().unwrap().join(".msb-leases");
        crate::data::fs::private_files::create_private_dir(&lease_dir).unwrap();
        let lock = lease_dir.join(format!(
            "{}.lock",
            sha256_hex(path.file_name().unwrap().as_encoded_bytes())
        ));
        let _storage =
            crate::data::fs::private_files::lock_private_exclusive(&lock, || Ok(())).unwrap();
        assert_eq!(
            RuntimeCatalogue::retire_layer(&state, layer, Some(&identity), &mut || Ok(())).unwrap(),
            LayerRetirement::Referenced
        );
        connection.execute_batch("DELETE FROM image_ref WHERE manifest_id = 1; DELETE FROM manifest_layer WHERE manifest_id = 1;").unwrap();
        assert_eq!(
            RuntimeCatalogue::retire_layer(&state, layer, Some(&identity), &mut || Ok(())).unwrap(),
            LayerRetirement::Referenced
        );
        assert!(path.is_file());
        connection.execute_batch("DELETE FROM image_ref WHERE manifest_id = 2; DELETE FROM manifest_layer WHERE manifest_id = 2;").unwrap();
        assert_eq!(
            RuntimeCatalogue::retire_layer(&state, layer, Some(&identity), &mut || Ok(())).unwrap(),
            LayerRetirement::Removed
        );
        assert_eq!(
            RuntimeCatalogue::retire_layer(&state, layer, Some(&identity), &mut || Ok(())).unwrap(),
            LayerRetirement::AlreadyAbsent
        );
        assert!(!path.exists());
    }

    #[test]
    fn tag_retargeted_after_preview_is_retained_and_content_aliases_are_live() {
        let sandbox = awman_test_support::TestSandbox::new();
        let state = BuiltinState::resolve(&sandbox.root().join("state"), |_| Ok(())).unwrap();
        let env = EnvSnapshot::with_overrides([
            (
                "AWMAN_HOME",
                sandbox.awman_home().to_string_lossy().into_owned(),
            ),
            ("AWMAN_TEST_ISOLATION", "1".into()),
        ]);
        let source = BuiltinStoreCleanup::at(state.home, env, Default::default());
        let digest = |value: &str| Digest::parse(&format!("sha256:{}", value.repeat(64))).unwrap();
        let record = InstalledImageIdentity {
            labels: BTreeMap::from([(
                REPO_LABEL.into(),
                format!("project-{}", uuid::Uuid::new_v4()),
            )]),
            size_bytes: 42,
            identity: ImageIdentity {
                reference: "awman-original:latest".into(),
                manifest_digest: digest("a"),
                config_digest: digest("b"),
                platform: OciPlatform::host_linux(),
                source: crate::data::config::image_source::ImageSourceKind::DockerStore,
            },
            acquisition_source: None,
        };
        let mut roots = ReferenceRoots::default();
        for source in RootSource::ALL {
            roots.record_complete(source, Vec::new());
        }
        roots.record_complete(
            RootSource::Workflows,
            vec![RootEntry::new(
                RootSource::Workflows,
                RootKind::Image,
                [record.identity.config_digest.to_string()],
                "failed resumable workflow",
            )],
        );
        let request = CleanupRequest::new(
            Arc::new(roots),
            Arc::new(ProtectedImages::none()),
            CleanupControl::unbounded(),
        );
        let mut view = View {
            registered: BTreeMap::from([("awman-renamed:latest".into(), record.clone())]),
            runtime: RuntimeCatalogue::default(),
        };
        let roots = view.roots(&request);
        assert!(matches!(
            roots.reference(RootKind::Image, ["awman-renamed:latest"]),
            Reference::Referenced { .. }
        ));
        let previous = fingerprint(&record, None);
        let mut replacement = record.clone();
        replacement.identity.config_digest = digest("c");
        view.registered
            .insert("awman-renamed:latest".into(), replacement.clone());
        assert_ne!(previous, fingerprint(&replacement, None));
        assert!(matches!(
            image_disposition(
                &source,
                &view,
                &request.roots,
                "awman-renamed:latest",
                &record,
                &request,
                false
            ),
            Disposition::Retained {
                reason: Retention {
                    kind: RetainKind::Referenced,
                    ..
                }
            }
        ));
    }
}
