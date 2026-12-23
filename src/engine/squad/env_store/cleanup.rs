//! The squad daemon's saved environment in the OS keychain. Only built into
//! a plan for `clean --squad-env`. Neither its revision nor its value ever
//! reaches a plan, a message or an error.

use std::sync::Arc;

use crate::data::cleanup::{
    ByteEstimate, CleanupCandidate, CleanupCategory, CleanupStore, Disposition, OwnershipKind,
    RemovalOutcome, ResourceIdentity, RetainKind, Retention, SafetyFacts, StoreKind, StoreStatus,
};
use crate::data::error::DataError;
use crate::data::fs::daemon_env::{DAEMON_ENV_ACCOUNT, DAEMON_ENV_SERVICE};
use crate::engine::cleanup::{producer_lock, CleanupRequest, CleanupSource, Inventory};
use crate::engine::squad::env_store::KeychainStore;

const CATEGORY: CleanupCategory = CleanupCategory::SquadEnvironment;

/// The keychain item, reduced to what cleanup may do with it.
pub trait SavedSquadEnvironment: Send + Sync {
    fn revision(&self) -> Result<Option<String>, DataError>;
    fn mutation_lock(&self) -> Result<Option<std::fs::File>, DataError> {
        Ok(None)
    }
    fn delete(&self) -> Result<(), DataError>;
}

impl SavedSquadEnvironment for KeychainStore {
    fn revision(&self) -> Result<Option<String>, DataError> {
        self.revision()
    }
    fn mutation_lock(&self) -> Result<Option<std::fs::File>, DataError> {
        self.mutation_lock()
    }

    fn delete(&self) -> Result<(), DataError> {
        self.clear_unlocked()
    }
}

pub struct SquadEnvironmentCleanup {
    store: CleanupStore,
    reviewed: std::sync::OnceLock<String>,
    /// `None` where the platform has no keychain.
    item: Option<Arc<dyn SavedSquadEnvironment>>,
}

impl SquadEnvironmentCleanup {
    pub const CATEGORIES: &'static [CleanupCategory] = &[CATEGORY];

    pub fn new(item: Option<Arc<dyn SavedSquadEnvironment>>) -> Self {
        Self {
            store: CleanupStore::new(StoreKind::Keychain, ""),
            reviewed: Default::default(),
            item,
        }
    }

    /// This host's keychain, when it has one.
    pub fn host(root: std::path::PathBuf) -> Self {
        Self::new(KeychainStore::platform_supported().then(|| {
            Arc::new(KeychainStore::new().with_root(root)) as Arc<dyn SavedSquadEnvironment>
        }))
    }
}

impl CleanupSource for SquadEnvironmentCleanup {
    fn store(&self) -> CleanupStore {
        self.store.clone()
    }

    fn categories(&self) -> &'static [CleanupCategory] {
        Self::CATEGORIES
    }

    fn inventory(&self, _request: &CleanupRequest) -> Inventory {
        let Some(item) = &self.item else {
            return Inventory::unavailable(self.store(), "this platform has no OS keychain");
        };
        match item.revision() {
            Err(e) => Inventory::unavailable(self.store(), e.to_string()),
            Ok(revision) => Inventory {
                candidates: revision
                    .map(|value| {
                        let _ = self.reviewed.set(value);
                        CleanupCandidate::new(
                            CATEGORY,
                            self.store(),
                            ResourceIdentity::KeychainItem {
                                service: DAEMON_ENV_SERVICE.into(),
                                account: DAEMON_ENV_ACCOUNT.into(),
                            },
                            format!("{DAEMON_ENV_SERVICE}/{DAEMON_ENV_ACCOUNT}"),
                            ByteEstimate::unknown(),
                            SafetyFacts::new(producer_lock(CATEGORY)).owned_by(
                                OwnershipKind::StoreRecord,
                                "awman's own keychain service and account",
                            ),
                            Disposition::Eligible,
                        )
                    })
                    .into_iter()
                    .collect(),
                stores: vec![StoreStatus::available(self.store())],
            },
        }
    }

    fn remove_by_identity(
        &self,
        candidate: &CleanupCandidate,
        _request: &CleanupRequest,
    ) -> RemovalOutcome {
        let ours = matches!(
            &candidate.identity,
            ResourceIdentity::KeychainItem { service, account }
                if service == DAEMON_ENV_SERVICE && account == DAEMON_ENV_ACCOUNT
        );
        let Some(item) = self.item.as_ref().filter(|_| ours) else {
            return RemovalOutcome::Retained(Retention::new(
                RetainKind::NotOwned,
                "is not the saved squad environment",
            ));
        };
        let _guard = match item.mutation_lock() {
            Ok(guard) => guard,
            Err(e) => {
                return RemovalOutcome::Retained(Retention::new(
                    RetainKind::LockBusy,
                    e.to_string(),
                ))
            }
        };
        match item.revision() {
            Ok(None) => RemovalOutcome::AlreadyAbsent,
            Ok(Some(current)) if self.reviewed.get() != Some(&current) => {
                RemovalOutcome::Retained(Retention::new(
                    RetainKind::Changed,
                    "the saved squad environment changed since review",
                ))
            }
            Ok(Some(_)) => match item.delete() {
                Ok(()) => RemovalOutcome::Deleted { reclaimed: None },
                Err(e) => RemovalOutcome::Failed {
                    error: e.to_string(),
                },
            },
            Err(e) => RemovalOutcome::Retained(Retention::new(
                RetainKind::UnreadableMetadata,
                e.to_string(),
            )),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicBool, Ordering};

    use super::*;
    use crate::data::cleanup::{ProtectedImages, ReferenceRoots, StoreAvailability};
    use crate::engine::cleanup::CleanupControl;

    struct Item {
        present: AtomicBool,
        locked: bool,
    }

    impl SavedSquadEnvironment for Item {
        fn revision(&self) -> Result<Option<String>, DataError> {
            Ok(self.present.load(Ordering::SeqCst).then(|| "rev".into()))
        }

        fn delete(&self) -> Result<(), DataError> {
            if self.locked {
                return Err(DataError::Other("the keychain is locked".into()));
            }
            self.present.store(false, Ordering::SeqCst);
            Ok(())
        }
    }

    fn source(locked: bool) -> SquadEnvironmentCleanup {
        SquadEnvironmentCleanup::new(Some(Arc::new(Item {
            present: AtomicBool::new(true),
            locked,
        })))
    }

    #[test]
    fn the_item_is_deleted_once_and_a_locked_keychain_is_a_failure() {
        let request = CleanupRequest::new(
            Arc::new(ReferenceRoots::unknown()),
            Arc::new(ProtectedImages::none()),
            CleanupControl::unbounded(),
        );
        let open = source(false);
        let item = open.inventory(&request).candidates.remove(0);
        assert!(item.is_eligible());
        assert!(matches!(
            open.remove_by_identity(&item, &request),
            RemovalOutcome::Deleted { .. }
        ));
        assert_eq!(
            open.remove_by_identity(&item, &request),
            RemovalOutcome::AlreadyAbsent
        );
        assert!(open.inventory(&request).candidates.is_empty());
        let locked = source(true);
        let item = locked.inventory(&request).candidates.remove(0);
        assert!(matches!(
            locked.remove_by_identity(&item, &request),
            RemovalOutcome::Failed { error } if error.contains("locked")
        ));
        let none = SquadEnvironmentCleanup::new(None).inventory(&request);
        assert_eq!(none.stores[0].availability, StoreAvailability::Unavailable);
    }
}
