//! Boundary tests: awman's default agent images, built by another job, pass
//! the checks `awman ready` applies to an `archive` image source for the
//! builtin runtime. Everything up to the runtime's own import runs, through
//! the production acquirer; nothing is booted and no engine is contacted.

use crate::support;
use awman::data::config::image_source::ImageSourceSpec;
use awman::data::oci_identity::OciPlatform;
use awman::engine::error::EngineError;
use awman::engine::oci::archive::prepare_runtime_archive;
use awman::engine::oci::{
    default_acquirer, AcquireLimits, AcquirePolicy, AcquireRequest, ImageAcquirer, OciCache,
};
use awman_test_support::capability::AgentImages;
use awman_test_support::fixtures::OciImageBuilder;
use awman_test_support::TestSandbox;
use std::collections::BTreeMap;
use std::io::Read;
use std::path::Path;

/// The bounds of the builtin runtime's image import
/// (`import_image_cancellable_in` in `src/engine/container/builtin/backend.rs`).
const LIMITS: AcquireLimits = AcquireLimits {
    max_archive_bytes: 32 << 30,
    max_layer_bytes: 8 << 30,
    max_layers: 256,
    min_free_bytes: 1 << 30,
};

/// What awman accepted, and the image defaults it will run with.
#[derive(Debug, serde::Serialize)]
struct Accepted {
    image: String,
    platform: String,
    manifest_digest: String,
    config_digest: String,
    bytes: u64,
    user: Option<String>,
    working_dir: Option<String>,
    entrypoint: serde_json::Value,
}

/// Take `archive` through acquisition and the projection the runtime imports.
/// The copies it needs are removed before it returns.
fn accept(sandbox: &TestSandbox, archive: &Path) -> Result<Accepted, EngineError> {
    let image = archive.file_stem().unwrap().to_string_lossy().into_owned();
    let state = sandbox.tmp().join(format!("state-{image}"));
    let tag = format!("{image}:latest");
    let acquired = default_acquirer(&state, LIMITS, &support::env_snapshot(sandbox)).acquire(
        &AcquireRequest {
            tag: tag.clone(),
            source: ImageSourceSpec::Archive {
                path: archive.to_path_buf(),
            },
            platform: OciPlatform::host_linux(),
            policy: AcquirePolicy::IfMissing,
            registries: BTreeMap::new(),
        },
        &mut |_| {},
    )?;
    let config = OciCache::open(&state)?
        .record_for_archive(&acquired.archive)?
        .expect("an acquired archive has a cache record")
        .config;
    let (projection, runtime_archive) = prepare_runtime_archive(&acquired, &tag, &LIMITS)?;
    let identity = &acquired.identity;
    let accepted = Accepted {
        entrypoint: entrypoint(&runtime_archive, &identity.config_digest.to_string()),
        platform: identity.platform.to_string(),
        manifest_digest: identity.manifest_digest.to_string(),
        config_digest: identity.config_digest.to_string(),
        bytes: acquired.bytes,
        user: config.user,
        working_dir: config.working_dir,
        image,
    };
    drop(projection);
    drop(acquired);
    std::fs::remove_dir_all(&state).expect("remove the image cache");
    Ok(accepted)
}

/// awman does not expose the entrypoint, so read it from the validated config.
fn entrypoint(archive: &Path, config_digest: &str) -> serde_json::Value {
    let name = config_digest.replace("sha256:", "blobs/sha256/");
    let mut tar = tar::Archive::new(std::fs::File::open(archive).expect("runtime archive"));
    let mut config = tar
        .entries()
        .expect("runtime archive entries")
        .map(|entry| entry.expect("runtime archive entry"))
        .find(|entry| entry.path().expect("entry path") == Path::new(&name))
        .expect("the runtime archive holds the image config");
    let mut text = String::new();
    config.read_to_string(&mut text).expect("image config");
    let config: serde_json::Value = serde_json::from_str(&text).expect("image config JSON");
    config["config"]["Entrypoint"].clone()
}

/// How the image differs from what awman's default images promise.
fn problems(image: &Accepted) -> Vec<String> {
    let mut problems = Vec::new();
    if image.image != "awman-base" && image.user.as_deref() != Some("awman") {
        problems.push(format!("user is {:?}, not awman", image.user));
    }
    if image.working_dir.as_deref() != Some("/workspace") {
        problems.push(format!(
            "working directory is {:?}, not /workspace",
            image.working_dir
        ));
    }
    if !(image.entrypoint.is_null() || image.entrypoint == serde_json::json!([])) {
        problems.push(format!("entrypoint is {}, not empty", image.entrypoint));
    }
    problems
}

#[test]
fn every_default_image_archive_is_accepted_for_the_builtin_runtime() {
    let sandbox = support::sandbox(
        "agent_images::every_default_image_archive_is_accepted_for_the_builtin_runtime",
    );
    let images = sandbox.require::<AgentImages>();
    let mut checked = Vec::new();
    for archive in &images.archives {
        sandbox.note("checking", &archive.display().to_string());
        let accepted = accept(&sandbox, archive)
            .unwrap_or_else(|e| panic!("awman refuses {}: {e}", archive.display()));
        println!("accepted {accepted:?}");
        assert_eq!(
            problems(&accepted),
            Vec::<String>::new(),
            "{}",
            archive.display()
        );
        checked.push(accepted);
    }
    assert_eq!(checked.len(), images.archives.len());
    // A passing test leaves no failure record, so name what was checked here.
    let evidence = awman_test_support::runtime_env::get()
        .evidence_dir
        .clone()
        .unwrap_or_else(|| sandbox.root().join("evidence"));
    std::fs::create_dir_all(&evidence).expect("evidence directory");
    std::fs::write(
        evidence.join("agent-images.json"),
        serde_json::to_vec_pretty(&checked).unwrap(),
    )
    .expect("write evidence");
    sandbox.finish();
}

/// The control for the test above: the same path accepts a sound image and
/// refuses it after one change, so acceptance means the checks ran.
#[test]
fn a_changed_image_archive_is_refused_by_the_same_checks() {
    let sandbox =
        support::sandbox("agent_images::a_changed_image_archive_is_refused_by_the_same_checks");
    let builder = OciImageBuilder::new()
        .layer(&[("etc/awman-control", b"layer\n")])
        .gzip(true);
    // `with_files` writes the manifest again from the layers as they are now.
    let write = |name: &str, image: awman_test_support::fixtures::OciImage| {
        image.write_archive(&sandbox.work().join(format!("{name}.tar")))
    };
    let extra: &[(&str, &[u8], u32)] = &[("etc/extra", b"extra\n", 0o644)];

    let sound = accept(
        &sandbox,
        &write("awman-sound", builder.build().with_files(extra)),
    )
    .expect("the unchanged image is accepted");
    // This synthetic image has no user and starts in `/`.
    assert_eq!(problems(&sound).len(), 2, "{sound:?}");

    let mut zstd = builder.build();
    zstd.layers[0].media_type = "application/vnd.oci.image.layer.v1.tar+zstd".into();
    let mut truncated = builder.build().with_files(extra);
    truncated.layers[0].bytes.pop();
    let foreign = builder.clone().architecture("s390x").build();
    for (name, image, reason) in [
        ("awman-zstd", zstd.with_files(extra), "zstd"),
        ("awman-truncated", truncated, "digest"),
        ("awman-foreign", foreign, "s390x"),
    ] {
        let error = accept(&sandbox, &write(name, image))
            .expect_err(name)
            .to_string();
        assert!(error.contains(reason), "{name}: {error}");
    }
    sandbox.finish();
}
