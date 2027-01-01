//! Real Engine exports use the same validator/cache as registry and archive imports.
use super::engine::{Cleanup, Engine};
use crate::support;
use awman::data::config::image_source::{ImageSourceKind, ImageSourceSpec};
use awman::data::oci_identity::OciPlatform;
use awman::engine::oci::{
    AcquireLimits, AcquirePolicy, AcquireRequest, CachingAcquirer, DiskSpace, ImageAcquirer,
};
use std::{collections::BTreeMap, path::Path, sync::Arc};

/// What the Engine's own archive says an image is.
struct Saved {
    config: String,
    /// The platform manifest, where the Engine's store keeps one.
    manifest: Option<String>,
}

/// Save `reference` to `archive` with `docker image save` and follow the
/// Engine's image Id through it to the image config.
///
/// The classic image store names an image by its config digest. The
/// containerd store (the default of a new Docker 29 installation) names it
/// by its manifest, or by an index when the image has other platforms or a
/// build attestation. Every blob is found by the SHA-256 of its bytes, so
/// the chain from the Id to the config is verified content, in either
/// archive layout.
fn saved_identity(engine: &Engine, reference: &str, archive: &Path) -> Saved {
    let id = engine.run_ok(&["image", "inspect", "--format", "{{.Id}}", reference]);
    engine
        .command()
        .args(["image", "save", "--output"])
        .arg(archive)
        .arg(reference)
        .run()
        .assert_success();
    // Manifests and configs are small; layers are not needed.
    const DOCUMENT_LIMIT: u64 = 4 << 20;
    let mut documents = BTreeMap::new();
    let mut tar = tar::Archive::new(std::fs::File::open(archive).unwrap());
    for entry in tar.entries().unwrap() {
        let mut entry = entry.unwrap();
        if !entry.header().entry_type().is_file() || entry.size() > DOCUMENT_LIMIT {
            continue;
        }
        let mut bytes = Vec::new();
        std::io::Read::read_to_end(&mut entry, &mut bytes).unwrap();
        let digest = format!(
            "sha256:{}",
            awman_test_support::fixtures::sha256_hex(&bytes)
        );
        documents.insert(digest, bytes);
    }
    let host = OciPlatform::host_linux();
    let mut digest = id;
    let mut manifest = None;
    loop {
        let bytes = documents
            .get(&digest)
            .unwrap_or_else(|| panic!("{digest} of {reference} is not in the Engine's archive"));
        let document: serde_json::Value = serde_json::from_slice(bytes).unwrap();
        if document.get("rootfs").is_some() {
            return Saved {
                config: digest,
                manifest,
            };
        }
        let next = if document.get("layers").is_some() {
            assert!(manifest.is_none(), "{digest}: a manifest names a manifest");
            manifest = Some(digest.clone());
            document["config"]["digest"].as_str().map(str::to_owned)
        } else {
            let mut matching = document["manifests"]
                .as_array()
                .unwrap_or_else(|| panic!("{digest} is no config, manifest or index"))
                .iter()
                .filter(|entry| {
                    entry["platform"]["os"] == host.os.as_str()
                        && entry["platform"]["architecture"] == host.architecture.as_str()
                })
                .filter_map(|entry| entry["digest"].as_str().map(str::to_owned));
            let first = matching.next();
            assert!(matching.next().is_none(), "{digest}: two host manifests");
            first
        };
        digest = next.unwrap_or_else(|| panic!("{digest} names nothing for this host"));
    }
}

struct Space;
impl DiskSpace for Space {
    fn available(&self, _: &Path) -> Option<u64> {
        Some(u64::MAX)
    }
}

#[test]
fn engine_export_and_docker_save_preserve_identity_and_cached_content() {
    let mut sandbox = support::sandbox(
        "docker::source::engine_export_and_docker_save_preserve_identity_and_cached_content",
    );
    let engine = Engine::grant(&mut sandbox);
    let base = engine.base_image();
    let tag = engine.unique_tag("awman-boundary-source");
    let cleanup = Cleanup::new(&engine);
    let (dockerfile, context) =
        engine.write_context("source", &format!("FROM {base}\nENV AWMAN_TEST_SOURCE=1\n"));
    cleanup.build_image(&tag, &dockerfile, &context);
    let archive = engine.sandbox.work().join("docker-save.tar");
    let expected = saved_identity(&engine, &tag, &archive);
    let state = engine.sandbox.root().join("source-cache");
    let acquirer = CachingAcquirer::new(
        &state,
        AcquireLimits {
            min_free_bytes: 0,
            ..AcquireLimits::default()
        },
        engine.snapshot(),
        Arc::new(Space),
    );
    let mut request = AcquireRequest {
        tag: tag.clone(),
        source: ImageSourceSpec::DockerStore {
            host: Some(engine.docker.host.clone()),
            tls: None,
            reference: Some(tag.clone()),
        },
        platform: OciPlatform::host_linux(),
        policy: AcquirePolicy::IfMissing,
        registries: BTreeMap::new(),
    };
    let imported = acquirer
        .acquire(&request, &mut |_| {})
        .expect("export from real Docker API");
    assert_eq!(imported.identity.config_digest.as_str(), expected.config);
    if let Some(manifest) = &expected.manifest {
        assert_eq!(imported.identity.manifest_digest.as_str(), manifest);
    }
    assert_eq!(imported.identity.source, ImageSourceKind::DockerStore);
    assert_eq!(imported.identity.platform, OciPlatform::host_linux());
    engine.run_ok(&["image", "rm", &tag]);
    // The source tag is gone, but its verified cache remains independently usable.
    request.policy = AcquirePolicy::CachedOnly;
    let cached = acquirer
        .acquire(&request, &mut |_| {})
        .expect("source-free cached acquisition");
    assert_eq!(cached.identity, imported.identity);
    request.policy = AcquirePolicy::Refresh;
    assert!(
        acquirer.acquire(&request, &mut |_| {}).is_err(),
        "removed source tag was still exported"
    );
    request.source = ImageSourceSpec::Archive { path: archive };
    let from_archive = acquirer
        .acquire(&request, &mut |_| {})
        .expect("real docker-save archive import");
    assert_eq!(
        from_archive.identity.config_digest,
        imported.identity.config_digest
    );
    assert_eq!(from_archive.identity.platform, imported.identity.platform);
    assert_eq!(from_archive.identity.source, ImageSourceKind::Archive);
    drop((from_archive, cached, imported));
    drop(cleanup);
    sandbox.finish();
}

/// Both TLS modes exercise the real Engine API and archive export. An
/// unauthenticated client must fail against mTLS before reaching that API.
#[test]
#[cfg(unix)]
fn tls_and_mutual_tls_engine_sources_verify_certificates_and_client_identity() {
    let mut sandbox = support::sandbox(
        "docker::source::tls_and_mutual_tls_engine_sources_verify_certificates_and_client_identity",
    );
    let engine = Engine::grant(&mut sandbox);
    let base = engine.base_image();
    let socket =
        engine.docker.host.strip_prefix("unix://").expect(
            "BLOCKED[docker]: TLS source proof requires a granted local Unix Engine socket",
        );
    let expected = saved_identity(&engine, &base, &engine.sandbox.work().join("base-save.tar"));
    for mutual in [false, true] {
        let endpoint = super::tls::Endpoint::start(engine.sandbox, Path::new(socket), mutual);
        let acquirer = CachingAcquirer::new(
            &engine
                .sandbox
                .root()
                .join(if mutual { "mtls-cache" } else { "tls-cache" }),
            AcquireLimits {
                min_free_bytes: 0,
                ..AcquireLimits::default()
            },
            engine.snapshot(),
            Arc::new(Space),
        );
        let mut request = AcquireRequest {
            tag: "tls-source:latest".into(),
            source: ImageSourceSpec::DockerStore {
                host: Some(endpoint.host.clone()),
                tls: Some(endpoint.tls.clone()),
                reference: Some(base.clone()),
            },
            platform: OciPlatform::host_linux(),
            policy: AcquirePolicy::Refresh,
            registries: BTreeMap::new(),
        };
        let imported = acquirer
            .acquire(&request, &mut |_| {})
            .expect("authenticated TLS Engine export");
        assert_eq!(imported.identity.config_digest.as_str(), expected.config);
        if let Some(manifest) = &expected.manifest {
            assert_eq!(imported.identity.manifest_digest.as_str(), manifest);
        }
        assert_eq!(imported.identity.source, ImageSourceKind::DockerStore);
        if mutual {
            if let ImageSourceSpec::DockerStore { tls: Some(tls), .. } = &mut request.source {
                tls.cert = None;
                tls.key = None;
            }
            assert!(
                acquirer.acquire(&request, &mut |_| {}).is_err(),
                "mTLS accepted no client certificate"
            );
        }
        if let ImageSourceSpec::DockerStore { tls, .. } = &mut request.source {
            *tls = Some(endpoint.tls.clone());
        }
        drop(imported);
        drop(endpoint);
        // Keep source identity unchanged while its transport is genuinely down.
        // Normal IfMissing acquisition must use the verified local cache.
        request.policy = AcquirePolicy::IfMissing;
        let cached = acquirer
            .acquire(&request, &mut |_| {})
            .expect("cached Engine image remains usable after source shutdown");
        assert_eq!(cached.identity.config_digest.as_str(), expected.config);
    }
    sandbox.finish();
}
