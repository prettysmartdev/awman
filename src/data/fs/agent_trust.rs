//! Per-content approvals for repository definitions and global host pings.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::data::error::DataError;
use crate::data::fs::private_files::{
    create_private_dir, read_private_approval_json as read_private_json_or_miss,
    write_private_json_atomic,
};

pub const TRUST_STORE_FILENAME: &str = "trusted-agents.json";
pub const TRUST_STORE_VERSION: u32 = 1;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "scope", rename_all = "lowercase")]
pub enum TrustEntry {
    Repo {
        git_root: PathBuf,
        name: String,
        sha256: String,
        approved_at: String,
    },
    Global {
        path: PathBuf,
        name: String,
        sha256: String,
        approved_at: String,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct TrustStoreFile {
    pub version: u32,
    pub entries: Vec<TrustEntry>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TrustKey {
    AwManifest {
        workspace: PathBuf,
        manifest: String,
    },
    Repo {
        git_root: PathBuf,
        name: String,
    },
    Global {
        path: PathBuf,
    },
}

#[derive(Debug, Clone)]
pub struct TrustStore {
    path: PathBuf,
    file: TrustStoreFile,
    pub load_warning: Option<String>,
}

impl TrustStore {
    pub fn path_for(data_home: &Path) -> PathBuf {
        data_home.join(TRUST_STORE_FILENAME)
    }

    /// Unreadable, corrupt and unsupported records are empty, never trusted.
    pub fn load(data_home: &Path) -> TrustStore {
        let path = Self::path_for(data_home);
        let result = (|| {
            match std::fs::symlink_metadata(&path) {
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
                Err(e) => return Err(e.to_string()),
                Ok(meta) => {
                    if !meta.is_file() || meta.file_type().is_symlink() {
                        return Err("not a private regular file".into());
                    }
                    #[cfg(unix)]
                    {
                        use std::os::unix::fs::MetadataExt;
                        if meta.mode() & 0o777 != 0o600
                            || meta.nlink() != 1
                            || meta.uid() != nix::unistd::geteuid().as_raw()
                        {
                            return Err("trust store must be owned by this user with mode 0600 and one link".into());
                        }
                    }
                }
            }
            let file = read_private_json_or_miss::<TrustStoreFile>(&path, 1024 * 1024)
                .map_err(|e| e.to_string())?
                .ok_or_else(|| "unsafe, oversized or corrupt trust store".to_string())?;
            if file.version != TRUST_STORE_VERSION {
                return Err(format!("unsupported trust store version {}", file.version));
            }
            Ok(Some(file))
        })();
        let (file, load_warning) = match result {
            Ok(file) => (file, None),
            Err(reason) => {
                let warning = format!(
                    "cannot load agent trust store {}: {reason}; treating it as empty",
                    path.display()
                );
                tracing::warn!("{warning}");
                (None, Some(warning))
            }
        };
        TrustStore {
            path,
            file: file.unwrap_or(TrustStoreFile {
                version: TRUST_STORE_VERSION,
                entries: Vec::new(),
            }),
            load_warning,
        }
    }

    pub fn is_trusted(&self, key: &TrustKey, sha256: &str) -> bool {
        let key = canonical_key(key);
        self.file.entries.iter().any(|entry| {
            entry_matches(entry, &key)
                && match entry {
                    TrustEntry::Repo {
                        sha256: approved, ..
                    }
                    | TrustEntry::Global {
                        sha256: approved, ..
                    } => approved == sha256,
                }
        })
    }

    /// Replace any old hash for the key, committing memory only after the atomic
    /// write succeeds. Concurrent writers can lose approvals, never gain trust.
    pub fn approve(&mut self, key: TrustKey, name: &str, sha256: &str) -> Result<(), DataError> {
        let key = canonical_key(&key);
        let parent = self.path.parent().unwrap_or(Path::new("."));
        if !parent.exists() {
            create_private_dir(parent)?;
        }
        let _lock = crate::data::fs::private_files::lock_private_exclusive(
            &self.path.with_extension("lock"),
            || Ok(()),
        )?;
        let mut file = Self::load(parent).file;
        file.entries.retain(|entry| !entry_matches(entry, &key));
        let approved_at = awman_time::Utc::now().to_rfc3339();
        let entry = match key {
            TrustKey::AwManifest { .. } => {
                return Err(DataError::Other("use the separate manifest store".into()))
            }
            TrustKey::Repo { git_root, name } => TrustEntry::Repo {
                git_root,
                name,
                sha256: sha256.into(),
                approved_at,
            },
            TrustKey::Global { path } => TrustEntry::Global {
                path,
                name: name.into(),
                sha256: sha256.into(),
                approved_at,
            },
        };
        file.entries.push(entry);
        let parent = self.path.parent().unwrap_or(Path::new("."));
        if !parent.exists() {
            create_private_dir(parent)?;
        }
        write_private_json_atomic(&self.path, &file, || Ok(()))?;
        self.file = file;
        self.load_warning = None;
        Ok(())
    }

    pub fn entries(&self) -> &[TrustEntry] {
        &self.file.entries
    }
}

pub fn canonical_key_path(path: &Path) -> PathBuf {
    std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

fn canonical_key(key: &TrustKey) -> TrustKey {
    match key {
        TrustKey::AwManifest { .. } => key.clone(),
        TrustKey::Repo { git_root, name } => TrustKey::Repo {
            git_root: canonical_key_path(git_root),
            name: name.clone(),
        },
        TrustKey::Global { path } => TrustKey::Global {
            path: canonical_key_path(path),
        },
    }
}

fn entry_matches(entry: &TrustEntry, key: &TrustKey) -> bool {
    match (entry, key) {
        (
            TrustEntry::Repo { git_root, name, .. },
            TrustKey::Repo {
                git_root: root,
                name: key_name,
            },
        ) => git_root == root && name == key_name,
        (TrustEntry::Global { path, .. }, TrustKey::Global { path: key_path }) => path == key_path,
        _ => false,
    }
}

/// Deliberately a separate schema and filename. Older versions rewrite unknown
/// scopes in trusted-agents.json; neither store can grant the other's trust.
pub struct AwManifestTrustStore;
#[derive(Serialize, Deserialize, Default)]
#[serde(deny_unknown_fields)]
struct ManifestFile {
    version: u32,
    entries: Vec<ManifestEntry>,
}
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct ManifestEntry {
    workspace: PathBuf,
    manifest: String,
    sha256: String,
    approved_at: String,
}

impl AwManifestTrustStore {
    pub fn path_for(home: &Path) -> PathBuf {
        home.join("trusted-aw-manifests.json")
    }

    fn load(path: &Path) -> Result<ManifestFile, DataError> {
        let invalid = || {
            DataError::Other(format!(
                "unsafe, corrupt or unsupported manifest trust store {}",
                path.display()
            ))
        };
        match std::fs::symlink_metadata(path) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                return Ok(ManifestFile {
                    version: 1,
                    entries: vec![],
                })
            }
            Err(_) => return Err(invalid()),
            Ok(m) if !m.is_file() => return Err(invalid()),
            _ => {}
        }
        let file =
            read_private_json_or_miss::<ManifestFile>(path, 1024 * 1024)?.ok_or_else(invalid)?;
        let mut seen = std::collections::HashSet::new();
        if file.version != 1
            || file.entries.iter().any(|e| {
                !e.workspace.is_absolute()
                    || e.manifest.is_empty()
                    || e.sha256.len() != 64
                    || !e.sha256.bytes().all(|c| c.is_ascii_hexdigit())
                    || awman_time::DateTime::parse_from_rfc3339(&e.approved_at).is_err()
                    || !seen.insert((&e.workspace, &e.manifest))
            })
        {
            return Err(invalid());
        }
        Ok(file)
    }
    pub fn is_trusted(home: &Path, key: &TrustKey, hash: &str) -> bool {
        let TrustKey::AwManifest {
            workspace,
            manifest,
        } = key
        else {
            return false;
        };
        Self::load(&Self::path_for(home)).is_ok_and(|f| {
            f.entries
                .iter()
                .any(|e| &e.workspace == workspace && &e.manifest == manifest && e.sha256 == hash)
        })
    }
    pub fn approve(home: &Path, key: &TrustKey, hash: &str) -> Result<(), DataError> {
        let TrustKey::AwManifest {
            workspace,
            manifest,
        } = key
        else {
            return Err(DataError::Other("expected a manifest trust key".into()));
        };
        let path = Self::path_for(home);
        if !home.exists() {
            create_private_dir(home)?;
        }
        let _lock = crate::data::fs::private_files::lock_private_exclusive(
            &path.with_extension("lock"),
            || Ok(()),
        )?;
        let mut file = Self::load(&path)?;
        file.entries
            .retain(|e| &e.workspace != workspace || &e.manifest != manifest);
        file.entries.push(ManifestEntry {
            workspace: workspace.clone(),
            manifest: manifest.clone(),
            sha256: hash.into(),
            approved_at: awman_time::Utc::now().to_rfc3339(),
        });
        if serde_json::to_vec_pretty(&file)
            .map_err(|source| DataError::ConfigSerialize { source })?
            .len()
            > 1024 * 1024
        {
            return Err(DataError::Other(
                "manifest approval store exceeds one MiB".into(),
            ));
        }
        write_private_json_atomic(&path, &file, || Ok(()))
    }
}
