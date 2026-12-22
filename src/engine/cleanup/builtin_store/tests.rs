use super::*;
use crate::data::builtin_state::{BuiltinState, ImageCatalogue};
use crate::data::cleanup::root_readers::{collect_roots, RootReader};
use crate::data::config::builtin_runtime::BuiltinBuilderConfig;
use crate::data::config::image_source::ImageSourceSpec;
use crate::data::fs::hash::sha256_hex;
use crate::data::image_build_lock::{BuildStoreKey, ImageBuildLockStore};
use crate::data::image_build_state::{PendingBuildKey, PendingBuiltImage, PendingBuiltImageStore};
use crate::data::oci_cache::{CacheRecord, ImageConfigSummary, OciCacheStore, RECORD_VERSION};
use crate::data::oci_identity::{
    BuiltImageIdentity, Digest, ImageIdentity, InstalledImageIdentity, OciPlatform,
};
use crate::engine::cleanup::{
    roots::{image_preparations::ImagePreparationRoots, RootInputs},
    CleanupControl,
};
use std::collections::BTreeMap;
use std::io::Write;
use std::os::unix::fs::{symlink, OpenOptionsExt};
use std::sync::Arc;

struct Fixture {
    sandbox: awman_test_support::TestSandbox,
    source: BuiltinStoreCleanup,
    cache: OciCacheStore,
    record: CacheRecord,
    request: CleanupRequest,
}

fn platform() -> OciPlatform {
    OciPlatform {
        os: "linux".into(),
        architecture: "arm64".into(),
        variant: None,
    }
}

fn digest(byte: &str) -> Digest {
    Digest::parse(&format!("sha256:{}", byte.repeat(64))).unwrap()
}

fn roots() -> ReferenceRoots {
    let mut roots = ReferenceRoots::default();
    for source in RootSource::ALL {
        roots.record_complete(source, Vec::new());
    }
    roots
}

fn request(roots: ReferenceRoots) -> CleanupRequest {
    CleanupRequest::new(
        Arc::new(roots),
        Arc::new(ProtectedImages::none()),
        CleanupControl::unbounded(),
    )
}

fn fixture() -> Fixture {
    let sandbox = awman_test_support::TestSandbox::new();
    let env = EnvSnapshot::with_overrides([
        (
            "AWMAN_HOME",
            sandbox.awman_home().to_string_lossy().into_owned(),
        ),
        ("HOME", sandbox.home().to_string_lossy().into_owned()),
        ("AWMAN_TEST_ISOLATION", "1".into()),
    ]);
    // A custom stateDir outside the data home, but inside the private fixture.
    let state = BuiltinState::resolve(&sandbox.root().join("custom-runtime"), |_| Ok(())).unwrap();
    let cache = OciCacheStore::open(&state.home).unwrap();
    let bytes = b"acquired archive fixture";
    let record = CacheRecord {
        version: RECORD_VERSION,
        identity: ImageIdentity {
            reference: "awman-project-demo:latest".into(),
            manifest_digest: digest("a"),
            config_digest: digest("b"),
            platform: platform(),
            source: ImageSourceKind::DockerStore,
        },
        archive_format: "oci-layout".into(),
        bytes: bytes.len() as u64,
        archive_sha256: sha256_hex(bytes),
        acquired_at: "2026-01-01T00:00:00Z".into(),
        locator: "local store".into(),
        source_fingerprint: None,
        config: ImageConfigSummary::default(),
    };
    std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(cache.archive_path(&record.archive_sha256))
        .unwrap()
        .write_all(bytes)
        .unwrap();
    cache
        .write_record(&record.archive_sha256, &record, || Ok(()))
        .unwrap();
    let source = BuiltinStoreCleanup::at(state.home, env, BuiltinRuntimeConfig::default());
    Fixture {
        sandbox,
        source,
        cache,
        record,
        request: request(roots()),
    }
}

fn candidate(fixture: &Fixture, request: &CleanupRequest) -> CleanupCandidate {
    let inventory = fixture.source.inventory(request);
    inventory
        .candidates
        .into_iter()
        .find(|candidate| {
            candidate.category == CleanupCategory::BuiltinOciArchive
                && candidate.label.ends_with(".tar")
        })
        .expect("archive candidate")
}

#[test]
fn cache_preview_and_mutation_share_archive_lease_and_custom_root() {
    let f = fixture();
    let path = f.cache.archive_path(&f.record.archive_sha256);
    assert!(!f.source.state_dir().starts_with(f.sandbox.awman_home()));
    let candidate = candidate(&f, &f.request);
    assert!(candidate.is_eligible(), "{:?}", candidate.disposition);
    assert!(!f.cache.lock_path().exists(), "preview created a lock");
    // A lease acquired after inventory must win revalidation.
    let cache_lock = f.cache.lock(false, || Ok(())).unwrap();
    let lease = f.cache.lease_shared(&f.record.archive_sha256).unwrap();
    drop(cache_lock);
    assert!(matches!(
        f.source.remove_by_identity(&candidate, &f.request),
        RemovalOutcome::Retained(Retention {
            kind: RetainKind::Active,
            ..
        })
    ));
    assert!(path.is_file());
    drop(lease);
    assert!(matches!(
        f.source.remove_by_identity(&candidate, &f.request),
        RemovalOutcome::Deleted { .. }
    ));
    assert_eq!(
        f.source.remove_by_identity(&candidate, &f.request),
        RemovalOutcome::AlreadyAbsent
    );
    assert!(!path.exists());
}

#[test]
fn cache_rejects_symlink_replacement_and_corrupt_record() {
    let f = fixture();
    let path = f.cache.archive_path(&f.record.archive_sha256);
    let reviewed = candidate(&f, &f.request);
    assert!(reviewed.is_eligible());
    let outside = f.sandbox.root().join("outside");
    std::fs::write(&outside, b"precious").unwrap();
    std::fs::remove_file(&path).unwrap();
    symlink(&outside, &path).unwrap();
    assert!(!candidate(&f, &f.request).is_eligible());
    assert!(matches!(
        f.source.remove_by_identity(&reviewed, &f.request),
        RemovalOutcome::Retained(Retention {
            kind: RetainKind::Changed,
            ..
        })
    ));
    assert_eq!(std::fs::read(&outside).unwrap(), b"precious");
    std::fs::remove_file(&path).unwrap();
    std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&path)
        .unwrap()
        .write_all(b"new")
        .unwrap();
    std::fs::write(f.cache.record_path(&f.record.archive_sha256), b"invalid").unwrap();
    assert!(!candidate(&f, &f.request).is_eligible());
    assert!(path.is_file());
}

#[test]
fn pending_receipts_and_new_builds_protect_archive_after_preview() {
    let f = fixture();
    let reviewed = candidate(&f, &f.request);
    assert!(reviewed.is_eligible());
    let home = f.sandbox.awman_home();
    let store = BuildStoreKey::AppleLocal;
    let reference = f.record.identity.reference.clone();
    let locks = ImageBuildLockStore::under_data_home(&home);
    let lease = locks.try_lock(&store, &reference).unwrap().unwrap();
    assert!(matches!(
        f.source.remove_by_identity(&reviewed, &f.request),
        RemovalOutcome::Retained(Retention {
            kind: RetainKind::LockBusy,
            ..
        })
    ));
    let pending = PendingBuiltImage {
        key: PendingBuildKey {
            store,
            reference: reference.clone(),
            install_tag: reference,
            platform: platform(),
        },
        identity: BuiltImageIdentity::new(
            Some(f.record.identity.config_digest.clone()),
            None,
            platform(),
        )
        .unwrap(),
    };
    let receipts = PendingBuiltImageStore::under_data_home(&home);
    receipts.save(&pending, || Ok(())).unwrap();
    drop(lease);
    assert!(matches!(
        f.source.remove_by_identity(&reviewed, &f.request),
        RemovalOutcome::Retained(Retention {
            kind: RetainKind::Active,
            ..
        })
    ));
    let reader = ImagePreparationRoots::new(RootInputs {
        env: f.source.env.clone(),
        invoking_repo: None,
        builtin_state_dir: Some(f.source.state_dir.clone()),
    });
    let result = reader.read(&mut || Ok(())).unwrap();
    assert!(result
        .entries
        .iter()
        .any(|entry| entry.kind == RootKind::OciArchive
            && entry
                .keys
                .contains(f.record.identity.config_digest.as_str())));
    let roots = collect_roots(&[&reader], &mut || Ok(()));
    assert!(!candidate(&f, &request(roots)).is_eligible());
    receipts.remove(&pending.key).unwrap();
    assert!(matches!(
        f.source.remove_by_identity(&reviewed, &f.request),
        RemovalOutcome::Deleted { .. }
    ));
}

#[test]
fn interrupted_identity_update_keeps_complete_catalogue() {
    let f = fixture();
    let catalogue = ImageCatalogue::new(f.source.state_dir());
    let tag = f.record.identity.reference.clone();
    let record = InstalledImageIdentity {
        labels: BTreeMap::new(),
        size_bytes: 42,
        identity: f.record.identity.clone(),
        acquisition_source: None,
    };
    let previous = BTreeMap::from([(tag.clone(), record.clone())]);
    catalogue.save(&previous, || Ok(())).unwrap();
    let mut next = previous.clone();
    next.insert("awman-other:latest".into(), record);
    assert!(catalogue
        .save(&next, || Err(DataError::Other(
            "interrupted before publish".into()
        )))
        .is_err());
    assert_eq!(catalogue.read().unwrap().unwrap(), previous);
    catalogue.save(&next, || Ok(())).unwrap();
    assert_eq!(catalogue.read().unwrap().unwrap(), next);
}

#[test]
fn enabled_builder_protects_tag_digest_and_renamed_alias_in_both_stores() {
    let mut f = fixture();
    f.source.config.builder = Some(BuiltinBuilderConfig {
        enabled: Some(true),
    });
    f.source.config.image_source = Some(ImageSourceSpec::DockerStore {
        host: None,
        tls: None,
        reference: None,
    });
    let catalogue = ImageCatalogue::new(f.source.state_dir());
    let live = f.record.identity.reference.clone();
    let alias = "awman-renamed:latest".to_owned();
    let record = InstalledImageIdentity {
        labels: BTreeMap::new(),
        size_bytes: 42,
        identity: f.record.identity.clone(),
        acquisition_source: f.source.config.image_source.clone(),
    };
    catalogue
        .save(
            &BTreeMap::from([(live.clone(), record.clone()), (alias.clone(), record)]),
            || Ok(()),
        )
        .unwrap();
    let mut roots = roots();
    roots.record_complete(
        RootSource::Workflows,
        vec![RootEntry::new(
            RootSource::Workflows,
            RootKind::Image,
            [live.clone()],
            "resumable workflow",
        )
        .family("awman-project-demo")],
    );
    let protected = f.source.builder_source_images(&request(roots.clone()));
    for store in [StoreKind::Builtin, StoreKind::Docker] {
        for key in [&live, &alias, &f.record.identity.config_digest.to_string()] {
            let retention = protected
                .retention(store, [key.as_str()])
                .expect("required source");
            assert_eq!(
                retention.detail,
                "enabled builder source for resumable workflow"
            );
        }
    }
    assert!(protected
        .retention(StoreKind::Docker, ["unrelated"])
        .is_none());
    assert!(protected.retention(StoreKind::Apple, [&*live]).is_none());
    let with_protection = CleanupRequest::new(
        Arc::new(roots),
        Arc::new(protected),
        CleanupControl::unbounded(),
    );
    let source_only = builder_source_retention(
        &with_protection,
        StoreKind::Docker,
        ["awman-project-demo-codex:latest"],
    )
    .unwrap();
    assert_eq!(
        source_only.detail,
        "enabled builder source for resumable workflow"
    );
    assert!(builder_source_retention(
        &with_protection,
        StoreKind::Docker,
        ["awman-unrelated:latest"]
    )
    .is_none());
    f.source.config.builder = None;
    assert!(f
        .source
        .builder_source_images(&f.request)
        .images()
        .is_empty());
}
