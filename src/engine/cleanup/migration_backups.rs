//! The database backups an earlier relocation left in the API root. awman
//! never reads them. Only their three exact filenames are candidates; the
//! live database is not one of them.

use std::path::PathBuf;

use crate::data::cleanup::{
    confined, ByteEstimate, CleanupCandidate, CleanupCategory, CleanupStore, ConfinedRemoval,
    Disposition, OwnershipKind, RemovalOutcome, ResourceIdentity, RetainKind, Retention,
    SafetyFacts, StoreKind, StoreStatus,
};
use crate::data::config::env::EnvSnapshot;
use crate::data::error::DataError;
use crate::data::fs::path_guard::TrustedBase;
use crate::data::fs::ApiPaths;
use crate::engine::cleanup::{producer_lock, CleanupRequest, CleanupSource, Inventory};

const CATEGORY: CleanupCategory = CleanupCategory::MigrationBackup;

/// The exact names `DataPaths::migrate_legacy_db` leaves behind.
const FILENAMES: [&str; 3] = [
    "awman.db.pre-migration",
    "awman.db-wal.pre-migration",
    "awman.db-shm.pre-migration",
];

pub struct MigrationBackupCleanup {
    store: CleanupStore,
    root: PathBuf,
    paths: crate::data::fs::DataPaths,
}

impl MigrationBackupCleanup {
    fn interrupted(&self) -> bool {
        !matches!(std::fs::symlink_metadata(self.paths.migration_journal_path()), Err(e) if e.kind() == std::io::ErrorKind::NotFound)
    }

    pub const CATEGORIES: &'static [CleanupCategory] = &[CATEGORY];

    pub fn from_env(env: &EnvSnapshot) -> Result<Self, DataError> {
        let root = TrustedBase::resolve(ApiPaths::from_env(env)?.root()).to_path_buf();
        Ok(Self {
            store: CleanupStore::new(StoreKind::DataHome, root.display().to_string()),
            paths: crate::data::fs::DataPaths::from_env(env)?,
            root,
        })
    }
}

impl CleanupSource for MigrationBackupCleanup {
    fn store(&self) -> CleanupStore {
        self.store.clone()
    }

    fn categories(&self) -> &'static [CleanupCategory] {
        Self::CATEGORIES
    }

    fn inventory(&self, request: &CleanupRequest) -> Inventory {
        // Windows can report NotFound for root/child when root is a file.
        // Check the root itself so that corruption is not mistaken for an
        // available, empty store.
        match std::fs::symlink_metadata(&self.root) {
            Ok(meta) if !meta.is_dir() || meta.file_type().is_symlink() => {
                return Inventory::unavailable(
                    self.store.clone(),
                    "the migration backup root is not a plain directory",
                );
            }
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
                return Inventory::unavailable(
                    self.store.clone(),
                    format!("cannot inspect the migration backup root: {e}"),
                );
            }
            _ => {}
        }
        let mut candidates = Vec::new();
        for name in FILENAMES {
            let meta = match std::fs::symlink_metadata(self.root.join(name)) {
                Ok(meta) => meta,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
                Err(e) => {
                    return Inventory::unavailable(
                        self.store.clone(),
                        format!("cannot inspect {name}: {e}"),
                    )
                }
            };
            let safety = SafetyFacts::new(producer_lock(CATEGORY));
            let inspected =
                confined::inspect(&self.root, name.as_ref(), &mut request.control.data_check());
            let (nodes, bytes, safety, disposition) = match inspected {
                Ok(None) => continue,
                Ok(Some(node)) if meta.is_file() => (
                    (node.root_node, node.node),
                    node.estimate(),
                    safety.owned_by(
                        OwnershipKind::OwnedRoot,
                        "a retired database backup in awman's API root",
                    ),
                    if self.interrupted() {
                        Disposition::retained(
                            RetainKind::UnknownReference,
                            "database migration is incomplete or unreadable",
                        )
                    } else {
                        Disposition::Eligible
                    },
                ),
                Ok(Some(_)) => (
                    (None, None),
                    ByteEstimate::unknown(),
                    safety,
                    Disposition::retained(RetainKind::NotOwned, "it is not a regular file"),
                ),
                Err(e) => (
                    (None, None),
                    ByteEstimate::unknown(),
                    safety,
                    Disposition::retained(RetainKind::NotOwned, e.to_string()),
                ),
            };
            if let Ok(identity) =
                ResourceIdentity::confined_path(&self.root, name, nodes.0, nodes.1)
            {
                candidates.push(CleanupCandidate::new(
                    CATEGORY,
                    self.store.clone(),
                    identity,
                    name,
                    bytes,
                    safety,
                    disposition,
                ));
            }
        }
        Inventory {
            candidates,
            stores: vec![StoreStatus::available(self.store.clone())],
        }
    }

    fn remove_by_identity(
        &self,
        candidate: &CleanupCandidate,
        request: &CleanupRequest,
    ) -> RemovalOutcome {
        let ours = matches!(
            &candidate.identity,
            ResourceIdentity::ConfinedPath { root, relative, .. }
                if root == &self.root
                    && relative.to_str().is_some_and(|name| FILENAMES.contains(&name))
        );
        if !ours {
            return RemovalOutcome::Retained(Retention::new(
                RetainKind::NotOwned,
                "is not a database backup",
            ));
        }
        use crate::data::fs::private_files::{create_private_dir, lock_private_timeout, LockMode};
        let lock = create_private_dir(self.paths.root()).and_then(|()| {
            lock_private_timeout(
                &self.paths.migration_lock_path(),
                LockMode::Exclusive,
                super::control::DEFAULT_LOCK_WAIT,
                request.control.data_check(),
            )
        });
        let Ok(Some(_lock)) = lock else {
            return RemovalOutcome::Retained(Retention::new(
                RetainKind::LockBusy,
                "cannot lock database migration",
            ));
        };
        if self.interrupted() {
            return RemovalOutcome::Retained(Retention::new(
                RetainKind::UnknownReference,
                "database migration is incomplete or unreadable",
            ));
        }
        match confined::remove(&candidate.identity, &mut request.control.data_check()) {
            Ok(ConfinedRemoval::Removed { .. }) => RemovalOutcome::Deleted { reclaimed: None },
            Ok(ConfinedRemoval::AlreadyAbsent) => RemovalOutcome::AlreadyAbsent,
            Ok(ConfinedRemoval::Unsupported) => RemovalOutcome::Retained(Retention::new(
                RetainKind::Unsupported,
                confined::UNSUPPORTED_REMOVAL,
            )),
            Ok(ConfinedRemoval::Changed { reason }) => {
                RemovalOutcome::Retained(Retention::new(RetainKind::Changed, reason))
            }
            Err(e) => RemovalOutcome::Failed {
                error: e.to_string(),
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use awman_test_support::{TestCase, TestSandbox};

    use super::*;
    use crate::engine::cleanup::worktrees::testing::{
        assert_kept, assert_path_eligibility, assert_path_removal, assert_retained, inputs, request,
    };

    #[test]
    fn only_the_exact_backups_are_removed_and_never_a_replacement() {
        let s = TestSandbox::for_test(TestCase::component(
            "engine::cleanup::migration_backups::tests::only_the_exact_backups_are_removed_and_never_a_replacement",
        ));
        let inputs = inputs(&s, None);
        let root = ApiPaths::from_env(&inputs.env)
            .unwrap()
            .root()
            .to_path_buf();
        std::fs::create_dir_all(root.join("awman.db-shm.pre-migration")).unwrap();
        for name in [
            "awman.db",
            "awman.db.pre-migration.old",
            FILENAMES[0],
            FILENAMES[1],
        ] {
            std::fs::write(root.join(name), "1234").unwrap();
        }
        let source = MigrationBackupCleanup::from_env(&inputs.env).unwrap();
        let found = source.inventory(&request(&inputs)).candidates;
        let labels: Vec<_> = found.iter().map(|c| c.label.as_str()).collect();
        assert_eq!(labels, FILENAMES);
        assert_retained(&found[2], RetainKind::NotOwned, "not a regular file");

        assert!(found[0].bytes.reclaimable_bytes.is_some());
        assert_path_eligibility(&found[0]);
        assert_path_removal(
            source.remove_by_identity(&found[0], &request(&inputs)),
            &root.join(FILENAMES[0]),
        );
        let journal = source.paths.migration_journal_path();
        std::fs::write(&journal, "{}").unwrap();
        assert_kept(
            source.remove_by_identity(&found[1], &request(&inputs)),
            RetainKind::UnknownReference,
            "migration",
        );
        std::fs::remove_file(journal).unwrap();
        // Another file took the reviewed name.
        let other = root.join("other");
        std::fs::write(&other, "5678").unwrap();
        std::fs::rename(&other, root.join(FILENAMES[1])).unwrap();
        assert_kept(
            source.remove_by_identity(&found[1], &request(&inputs)),
            if cfg!(unix) {
                RetainKind::Changed
            } else {
                RetainKind::Unsupported
            },
            "",
        );
        assert!(root.join("awman.db").exists() && root.join(FILENAMES[1]).exists());
        std::fs::rename(&root, root.with_extension("moved")).unwrap();
        std::fs::write(&root, "not a directory").unwrap();
        assert_eq!(
            source.inventory(&request(&inputs)).stores[0].availability,
            crate::data::cleanup::StoreAvailability::Unavailable
        );
    }
}
