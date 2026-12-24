//! Worker lease images use the worker's database and build and reservation
//! locks. Docker inspections and removals use the same pinned local CLI as
//! the other images in this plan.

use std::sync::Arc;

use crate::command::error::CommandError;
use crate::command::worker::images;
use crate::data::cleanup::{
    ByteEstimate, CleanupCandidate, CleanupCategory, CleanupStore, Disposition, OwnershipKind,
    RemovalOutcome, ResourceIdentity, RetainKind, Retention, RootKind, SafetyFacts, SharedDatabase,
    StoreKind, StoreStatus,
};
use crate::data::config::env::EnvSnapshot;
use crate::data::fs::DataPaths;
use crate::data::image_build_lock::BuildStoreKey;
use crate::data::worker::lease_image_store::LeaseImageStore;
use crate::data::worker::lease_images::LeaseImageRecord;
use crate::engine::agent_runtime::AgentRuntimeEngine;
use crate::engine::cleanup::builtin_store::builder_source_retention;
use crate::engine::cleanup::{producer_lock, CleanupRequest, CleanupSource, Inventory};

use crate::data::image_inputs::INPUTS_LABEL;
use crate::engine::cleanup::docker::{DockerCleanup, LEASE_OWNER_LABEL};
use crate::engine::container::runtime::ImageMetadata;

const CATEGORY: CleanupCategory = CleanupCategory::LeaseImage;

pub(super) struct LeaseImageCleanup {
    runtime: Arc<dyn AgentRuntimeEngine>,
    env: EnvSnapshot,
    docker: Option<Arc<DockerCleanup>>,
    key: BuildStoreKey,
    store: CleanupStore,
}

impl LeaseImageCleanup {
    /// `None` for a runtime that keeps no lease images.
    pub(super) fn new(
        runtime: Arc<dyn AgentRuntimeEngine>,
        env: EnvSnapshot,
        docker: Option<Arc<DockerCleanup>>,
    ) -> Result<Option<Self>, CommandError> {
        if !images::supported(runtime.as_ref()) {
            return Ok(None);
        }
        let key = images::store_key(runtime.as_ref(), &env)?;
        let store = match &key {
            BuildStoreKey::Docker { endpoint } => docker.as_ref().map_or_else(
                || CleanupStore::new(StoreKind::Docker, endpoint),
                |source| source.store(),
            ),
            BuildStoreKey::AppleLocal => CleanupStore::new(StoreKind::Apple, ""),
        };
        Ok(Some(Self {
            docker,
            runtime,
            env,
            key,
            store,
        }))
    }

    fn records(&self, writable: bool) -> Result<Option<LeaseImageStore>, CommandError> {
        let db = if writable {
            SharedDatabase::for_removal(&self.env)
        } else {
            SharedDatabase::open(&self.env)
        };
        match db {
            SharedDatabase::Absent => Ok(None),
            SharedDatabase::Open(db) => Ok(LeaseImageStore::existing(db)?),
            SharedDatabase::Unreadable(reason) => Err(CommandError::Other(reason)),
        }
    }

    fn inspect(
        &self,
        record: &LeaseImageRecord,
        request: &CleanupRequest,
    ) -> Result<Option<ImageMetadata>, CommandError> {
        match &self.docker {
            Some(docker) => docker
                .lease_image(&record.image_id, request)
                .map_err(CommandError::Other),
            None => Ok(self.runtime.inspect_image(&record.tag)?),
        }
    }

    fn disposition(
        &self,
        record: &LeaseImageRecord,
        image: &ImageMetadata,
        in_use: bool,
        request: &CleanupRequest,
    ) -> Disposition {
        let keys = || [record.tag.as_str(), record.image_id.as_str()];
        if image.id != record.image_id
            || image.tags != [record.tag.as_str()]
            || !record
                .inputs_hash
                .matches_label(image.labels.get(INPUTS_LABEL).map(String::as_str))
        {
            return Disposition::retained(
                RetainKind::Changed,
                "the worker image or its tags have changed",
            );
        }
        if self.docker.is_some() {
            let owner =
                DataPaths::from_env(&self.env).map(|paths| images::owner_label(paths.root()));
            if !matches!(owner, Ok(ref owner) if image.labels.get(LEASE_OWNER_LABEL) == Some(owner))
            {
                return Disposition::retained(
                    RetainKind::NotOwned,
                    "the worker ownership label does not match",
                );
            }
        }
        if in_use {
            Disposition::retained(RetainKind::Active, "an active worker lease uses it")
        } else if let Some(reason) = builder_source_retention(request, self.store.kind, keys()) {
            Disposition::Retained { reason }
        } else {
            request
                .roots
                .reference(RootKind::Image, keys())
                .disposition()
        }
    }

    fn list(&self, request: &CleanupRequest) -> Result<Vec<CleanupCandidate>, CommandError> {
        let Some(store) = self.records(false)? else {
            return Ok(Vec::new());
        };
        let key = self.key.describe();
        let in_use = store.in_use(&key)?;
        let mut found = Vec::new();
        for record in store.records(&key, None)? {
            if let Err(interrupted) = request.control.check() {
                return Err(CommandError::Other(interrupted.to_string()));
            }
            let (bytes, disposition) = if self.store.kind == StoreKind::Apple {
                (
                    ByteEstimate::unknown(),
                    Disposition::retained(
                        RetainKind::Unsupported,
                        "Apple Containers removes images by name only",
                    ),
                )
            } else {
                match self.inspect(&record, request)? {
                    Some(image) => (
                        if image.size_bytes == 0 {
                            ByteEstimate::unknown()
                        } else {
                            ByteEstimate::logical_only(image.size_bytes).shared(&record.image_id)
                        },
                        self.disposition(&record, &image, in_use.contains(&record.tag), request),
                    ),
                    None => (
                        ByteEstimate::unknown(),
                        Disposition::retained(
                            RetainKind::Changed,
                            "the recorded image is no longer present",
                        ),
                    ),
                }
            };
            found.push(CleanupCandidate::new(
                CATEGORY,
                self.store.clone(),
                ResourceIdentity::StoreRecord {
                    key: record.tag.clone(),
                    revision: Some(record.image_id.clone()),
                },
                &record.tag,
                bytes,
                SafetyFacts::new(producer_lock(CATEGORY))
                    .owned_by(
                        OwnershipKind::StoreRecord,
                        "the worker's lease image record",
                    )
                    .fingerprint(&record.image_id),
                disposition,
            ));
        }
        Ok(found)
    }

    fn remove(
        &self,
        candidate: &CleanupCandidate,
        request: &CleanupRequest,
    ) -> Result<RemovalOutcome, CommandError> {
        let retained =
            |kind, detail: &str| Ok(RemovalOutcome::Retained(Retention::new(kind, detail)));
        let ResourceIdentity::StoreRecord { key: tag, revision } = &candidate.identity else {
            return retained(RetainKind::NotOwned, "is not a lease image");
        };
        if self.store.kind != StoreKind::Docker {
            return retained(RetainKind::Unsupported, "cannot remove by identity");
        }
        let paths = DataPaths::from_env(&self.env)?;
        let locks =
            crate::data::image_build_lock::ImageBuildLockStore::under_data_home(paths.root());
        let reference =
            crate::engine::image_prep::AgentImagePreparer::normalize_build_reference(tag);
        let Some(_build) = locks.try_lock(&self.key, &reference)? else {
            return retained(RetainKind::LockBusy, "an image build is active");
        };
        let wait = request
            .control
            .with_timeout(crate::engine::cleanup::control::DEFAULT_LOCK_WAIT);
        let Ok(_reservation) = LeaseImageStore::lock_checked(paths.root(), wait.data_check())
        else {
            return retained(
                RetainKind::LockBusy,
                "cannot lock the worker's image records",
            );
        };
        let Some(store) = self.records(true)? else {
            return Ok(RemovalOutcome::AlreadyAbsent);
        };
        let key = self.key.describe();
        let in_use = store.in_use(&key)?.contains(tag);
        let record = store
            .records(&key, None)?
            .into_iter()
            .find(|record| &record.tag == tag);
        let Some(record) = record else {
            return Ok(RemovalOutcome::AlreadyAbsent);
        };
        if Some(&record.image_id) != revision.as_ref() {
            return retained(RetainKind::Changed, "it was rebuilt since it was reviewed");
        }
        let Some(image) = self.inspect(&record, request)? else {
            return Ok(RemovalOutcome::AlreadyAbsent);
        };
        if let Disposition::Retained { reason } = self.disposition(&record, &image, in_use, request)
        {
            return Ok(RemovalOutcome::Retained(reason));
        }
        if request.control.check().is_err() {
            return retained(RetainKind::Other, "cancelled before image removal");
        }
        let outcome = match &self.docker {
            Some(docker) => docker.remove_lease_image(&record.image_id),
            None => match self.runtime.remove_image(&record.image_id) {
                Ok(()) => RemovalOutcome::Deleted { reclaimed: None },
                Err(e) => RemovalOutcome::Failed {
                    error: e.to_string(),
                },
            },
        };
        if matches!(
            outcome,
            RemovalOutcome::Deleted { .. } | RemovalOutcome::AlreadyAbsent
        ) {
            if let Err(e) = store.forget(&key, tag) {
                return Ok(RemovalOutcome::Failed {
                    error: e.to_string(),
                });
            }
        }
        Ok(outcome)
    }
}

impl CleanupSource for LeaseImageCleanup {
    fn store(&self) -> CleanupStore {
        self.store.clone()
    }

    fn categories(&self) -> &'static [CleanupCategory] {
        &[CATEGORY]
    }

    fn inventory(&self, request: &CleanupRequest) -> Inventory {
        match self.list(request) {
            Ok(candidates) => Inventory {
                candidates,
                stores: Vec::new(),
            },
            Err(e) => Inventory {
                candidates: Vec::new(),
                stores: vec![StoreStatus {
                    category: Some(CATEGORY),
                    ..StoreStatus::unavailable(self.store.clone(), e.to_string())
                }],
            },
        }
    }

    fn remove_by_identity(
        &self,
        candidate: &CleanupCandidate,
        request: &CleanupRequest,
    ) -> RemovalOutcome {
        self.remove(candidate, request).unwrap_or_else(|e| {
            RemovalOutcome::Retained(Retention::new(
                RetainKind::UnreadableMetadata,
                e.to_string(),
            ))
        })
    }
}
