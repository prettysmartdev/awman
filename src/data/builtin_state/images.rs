//! Read-only view of the pinned builtin runtime catalogue and atomic awman
//! attribution records. Runtime mutations remain the SDK's responsibility.

use std::collections::{BTreeMap, BTreeSet};
use std::io::Read;
use std::path::{Path, PathBuf};

use rusqlite::{Connection, OpenFlags};

use super::{BuiltinState, RUNTIME_VERSION_FILE};
use crate::data::error::DataError;
use crate::data::fs::hash::sha256_hex;
use crate::data::fs::private_files::{open_private_file, write_private_json_atomic};
use crate::data::oci_identity::{Digest, InstalledImageIdentity};

const IDENTITIES: &str = "awman-images.json";
const MAX_CATALOGUE_BYTES: u64 = 32 << 20;

fn invalid(reason: &str) -> DataError {
    DataError::BuiltinState(reason.into())
}

#[derive(Clone)]
pub struct ImageCatalogue {
    root: PathBuf,
}

impl ImageCatalogue {
    pub fn new(root: &Path) -> Self {
        Self { root: root.into() }
    }

    pub fn path(&self) -> PathBuf {
        self.root.join(IDENTITIES)
    }

    pub fn read(&self) -> Result<Option<BTreeMap<String, InstalledImageIdentity>>, DataError> {
        let path = self.path();
        match std::fs::symlink_metadata(&path) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(DataError::io(&path, e)),
            Ok(meta) if !meta.is_file() || meta.len() > MAX_CATALOGUE_BYTES => {
                return Err(invalid("invalid builtin image identity catalogue"));
            }
            Ok(_) => {}
        }
        let mut bytes = Vec::new();
        open_private_file(&path)?
            .take(MAX_CATALOGUE_BYTES + 1)
            .read_to_end(&mut bytes)
            .map_err(|e| DataError::io(&path, e))?;
        if bytes.len() as u64 > MAX_CATALOGUE_BYTES {
            return Err(invalid("builtin image identity catalogue too large"));
        }
        let records = serde_json::from_slice(&bytes)
            .map_err(|_| invalid("invalid builtin image identity catalogue"))?;
        Ok(Some(records))
    }

    /// Callers hold the existing catalogue lock. An interrupted write leaves
    /// the previous complete catalogue or the new complete catalogue.
    pub fn save(
        &self,
        records: &BTreeMap<String, InstalledImageIdentity>,
        check: impl FnMut() -> Result<(), DataError>,
    ) -> Result<(), DataError> {
        write_private_json_atomic(&self.path(), records, check)
    }
}

#[derive(Debug, Clone)]
pub struct RuntimeImage {
    pub id: i64,
    pub manifest_id: i64,
    pub tag: String,
    pub manifest: String,
    pub config: String,
    pub revision: String,
    pub layers: BTreeSet<String>,
}

#[derive(Debug, Clone)]
pub struct RuntimeLayer {
    pub id: i64,
    pub digest: String,
    pub manifest_ids: BTreeSet<i64>,
    pub bytes: Option<u64>,
}

impl RuntimeLayer {
    /// Pinned SDK EROFS pathname, derived only from a validated diff ID.
    pub fn relative_path(&self) -> Result<PathBuf, DataError> {
        digest(&self.digest)?;
        Ok(PathBuf::from("cache/layers").join(format!("{}.erofs", self.digest.replace(':', "_"))))
    }

    pub fn revision(&self) -> String {
        sha256_hex(format!("{}:{}", self.id, self.digest))
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum LayerRetirement {
    Removed,
    AlreadyAbsent,
    Changed,
    Referenced,
}

#[derive(Debug, Clone)]
pub struct RuntimeSandbox {
    pub id: i64,
    pub name: String,
    pub status: String,
    pub labels: BTreeMap<String, String>,
    pub revision: String,
}

#[derive(Debug, Default)]
pub struct RuntimeCatalogue {
    pub images: Vec<RuntimeImage>,
    pub layers: Vec<RuntimeLayer>,
    pub sandboxes: Vec<RuntimeSandbox>,
    /// Includes every sandbox rootfs, even those not owned by awman, and
    /// every indexed snapshot (the SDK's own image deletion root set).
    pub retained_manifests: BTreeSet<i64>,
}

fn db_error(_: rusqlite::Error) -> DataError {
    invalid("builtin runtime catalogue could not be read")
}

fn digest(value: &str) -> Result<(), DataError> {
    Digest::parse(value).map_err(|_| invalid("invalid builtin runtime digest"))?;
    Ok(())
}

impl RuntimeCatalogue {
    fn db_path(state: &BuiltinState) -> Result<PathBuf, DataError> {
        state.validate_existing()?;
        let marker = state.home.join(RUNTIME_VERSION_FILE);
        let mut protocol = String::new();
        open_private_file(&marker)?
            .take(128)
            .read_to_string(&mut protocol)
            .map_err(|e| DataError::io(&marker, e))?;
        if protocol != crate::data::builtin_runtime::WORKER_PROTOCOL {
            return Err(invalid("incompatible builtin runtime catalogue protocol"));
        }
        let db = state.home.join("db");
        BuiltinState::at(&db).validate_existing()?;
        let path = db.join("msb.db");
        // SQLite opens its own journal paths. Refuse special files and
        // symlink substitutions there as well as at the database itself.
        for file in ["msb.db", "msb.db-wal", "msb.db-shm", "msb.db-journal"] {
            let file = db.join(file);
            match std::fs::symlink_metadata(&file) {
                Ok(meta) if meta.is_file() => {}
                Err(e) if file != path && e.kind() == std::io::ErrorKind::NotFound => {}
                _ => return Err(invalid("unsafe or missing builtin runtime database file")),
            }
        }
        Ok(path)
    }

    /// Refuse unknown protocols before opening the database. No SDK opening,
    /// migrations, reconciliation, repair or marker creation during preview.
    pub fn read(
        state: &BuiltinState,
        mut check: impl FnMut() -> Result<(), DataError>,
    ) -> Result<Self, DataError> {
        let mut connection = crate::data::fs::api_db::cleanup_reader(&Self::db_path(state)?)?;
        connection
            .busy_timeout(std::time::Duration::from_millis(100))
            .map_err(db_error)?;
        let tx = connection.savepoint().map_err(db_error)?;
        let mut result = Self::default();
        // These tables/columns are the pinned SDK's catalogue schema.
        // A failed join, missing table or malformed row is unknown.
        {
            let mut stmt = tx.prepare(
                "SELECT r.id, r.reference, r.manifest_id, m.digest, c.digest, r.created_at, r.updated_at
                 FROM image_ref r LEFT JOIN manifest m ON m.id = r.manifest_id
                 LEFT JOIN config c ON c.manifest_id = m.id"
            ).map_err(db_error)?;
            let mut rows = stmt.query([]).map_err(db_error)?;
            while let Some(row) = rows.next().map_err(db_error)? {
                check()?;
                let id: i64 = row.get(0).map_err(db_error)?;
                let tag: String = row.get(1).map_err(db_error)?;
                let manifest: String = row.get(3).map_err(db_error)?;
                let config: String = row.get(4).map_err(db_error)?;
                let created: Option<String> = row.get(5).map_err(db_error)?;
                let updated: Option<String> = row.get(6).map_err(db_error)?;
                digest(&manifest)?;
                digest(&config)?;
                let revision = sha256_hex(format!(
                    "{id}\n{tag}\n{manifest}\n{config}\n{created:?}\n{updated:?}"
                ));
                result.images.push(RuntimeImage {
                    id,
                    tag,
                    manifest_id: row.get(2).map_err(db_error)?,
                    manifest,
                    config,
                    revision,
                    layers: BTreeSet::new(),
                });
            }
        }
        {
            let mut stmt = tx
                .prepare(
                    "SELECT l.diff_id, l.erofs_size_bytes, ml.manifest_id, l.id
                 FROM layer l LEFT JOIN manifest_layer ml ON ml.layer_id = l.id",
                )
                .map_err(db_error)?;
            let mut rows = stmt.query([]).map_err(db_error)?;
            let mut layers = BTreeMap::<String, RuntimeLayer>::new();
            while let Some(row) = rows.next().map_err(db_error)? {
                check()?;
                let digest_string: String = row.get(0).map_err(db_error)?;
                digest(&digest_string)?;
                let bytes: Option<i64> = row.get(1).map_err(db_error)?;
                let id = row.get(3).map_err(db_error)?;
                let layer = layers
                    .entry(digest_string.clone())
                    .or_insert_with(|| RuntimeLayer {
                        id,
                        digest: digest_string,
                        manifest_ids: BTreeSet::new(),
                        bytes: bytes.and_then(|n| u64::try_from(n).ok()),
                    });
                if let Some(manifest) = row.get::<_, Option<i64>>(2).map_err(db_error)? {
                    layer.manifest_ids.insert(manifest);
                }
            }
            result.layers = layers.into_values().collect();
            for image in &mut result.images {
                check()?;
                image.layers = result
                    .layers
                    .iter()
                    .filter(|layer| layer.manifest_ids.contains(&image.manifest_id))
                    .map(|layer| layer.digest.clone())
                    .collect();
            }
        }
        {
            let mut stmt = tx.prepare(
                "SELECT manifest_id FROM sandbox_rootfs WHERE manifest_id IS NOT NULL
                 UNION SELECT m.id FROM manifest m JOIN snapshot_index s ON s.image_manifest_digest = m.digest"
            ).map_err(db_error)?;
            let mut rows = stmt.query([]).map_err(db_error)?;
            while let Some(row) = rows.next().map_err(db_error)? {
                check()?;
                result
                    .retained_manifests
                    .insert(row.get(0).map_err(db_error)?);
            }
        }
        {
            #[derive(serde::Deserialize)]
            struct Labels {
                #[serde(default)]
                labels: BTreeMap<String, String>,
            }
            let mut stmt = tx
                .prepare("SELECT id, name, status, config, created_at, updated_at FROM sandbox")
                .map_err(db_error)?;
            let mut rows = stmt.query([]).map_err(db_error)?;
            while let Some(row) = rows.next().map_err(db_error)? {
                check()?;
                let id = row.get(0).map_err(db_error)?;
                let name: String = row.get(1).map_err(db_error)?;
                let status: String = row.get(2).map_err(db_error)?;
                let config: String = row.get(3).map_err(db_error)?;
                let created: Option<String> = row.get(4).map_err(db_error)?;
                let updated: Option<String> = row.get(5).map_err(db_error)?;
                let labels: Labels = serde_json::from_str(&config)
                    .map_err(|_| invalid("invalid builtin sandbox metadata"))?;
                let revision = sha256_hex(format!(
                    "{id}\n{name}\n{status}\n{created:?}\n{updated:?}\n{config}"
                ));
                result.sandboxes.push(RuntimeSandbox {
                    id,
                    name,
                    status,
                    labels: labels.labels,
                    revision,
                });
            }
        }
        tx.commit().map_err(db_error)?;
        Ok(result)
    }

    /// Retire one orphaned layer under the caller's import, image, catalogue
    /// and SDK storage leases. The SQLite write transaction excludes any new
    /// catalogue reference during revalidation and unlink. An interrupted
    /// unlink/commit leaves the orphan row as recovery evidence: no manifest
    /// can reference it, and the next cleanup can retire the empty record.
    pub fn retire_layer(
        state: &BuiltinState,
        layer: &RuntimeLayer,
        payload: Option<&crate::data::cleanup::ResourceIdentity>,
        check: &mut dyn FnMut() -> Result<(), DataError>,
    ) -> Result<LayerRetirement, DataError> {
        use crate::data::cleanup::{confined, ResourceIdentity};
        use rusqlite::OptionalExtension;
        let path = Self::db_path(state)?;
        let mut connection = Connection::open_with_flags(
            path,
            OpenFlags::SQLITE_OPEN_READ_WRITE
                | OpenFlags::SQLITE_OPEN_NO_MUTEX
                | OpenFlags::SQLITE_OPEN_NOFOLLOW,
        )
        .map_err(db_error)?;
        connection
            .busy_timeout(std::time::Duration::from_millis(100))
            .map_err(db_error)?;
        let tx = connection
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
            .map_err(db_error)?;
        let current: Option<i64> = tx
            .query_row(
                "SELECT id FROM layer WHERE diff_id = ?1",
                [&layer.digest],
                |row| row.get(0),
            )
            .optional()
            .map_err(db_error)?;
        match current {
            None => return Ok(LayerRetirement::AlreadyAbsent),
            Some(id) if id != layer.id => return Ok(LayerRetirement::Changed),
            Some(_) => {}
        }
        let used: bool = tx
            .query_row(
                "SELECT EXISTS (SELECT 1 FROM manifest_layer WHERE layer_id = ?1)",
                [layer.id],
                |row| row.get(0),
            )
            .map_err(db_error)?;
        if used {
            return Ok(LayerRetirement::Referenced);
        }
        check()?;
        let relative = layer.relative_path()?;
        match payload {
            Some(
                identity @ ResourceIdentity::ConfinedPath {
                    root,
                    relative: reviewed,
                    ..
                },
            ) if root == &state.home && reviewed == &relative => {
                match confined::remove(identity, check)? {
                    confined::ConfinedRemoval::Removed { .. }
                    | confined::ConfinedRemoval::AlreadyAbsent => {}
                    confined::ConfinedRemoval::Changed { .. }
                    | confined::ConfinedRemoval::Unsupported => {
                        return Ok(LayerRetirement::Changed)
                    }
                }
            }
            None => {
                if confined::inspect(&state.home, &relative, check)?.is_some() {
                    return Ok(LayerRetirement::Changed);
                }
            }
            Some(_) => return Ok(LayerRetirement::Changed),
        }
        // Once unlink succeeds, finish the database change without observing
        // cancellation again. Failure preserves the unreferenced row.
        if payload.is_some() {
            let parent = state
                .home
                .join(relative)
                .parent()
                .expect("layer parent")
                .to_path_buf();
            std::fs::File::open(&parent)
                .and_then(|file| file.sync_all())
                .map_err(|e| DataError::io(&parent, e))?;
        }
        tx.execute(
            "DELETE FROM layer WHERE id = ?1 AND diff_id = ?2",
            rusqlite::params![layer.id, layer.digest],
        )
        .map_err(db_error)?;
        tx.commit().map_err(db_error)?;
        Ok(LayerRetirement::Removed)
    }
}
