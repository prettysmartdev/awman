//! Boundary tests: Apple Containers (`container` CLI with its service
//! running). macOS only; on other platforms the tests are listed and
//! counted as `not-applicable`, never silently absent.

use crate::support;
use awman::engine::container::ContainerRuntime;
use awman_test_support::capability::AppleContainers;

struct OwnedFixture<'a> {
    sandbox: &'a awman_test_support::TestSandbox,
    tag: String,
}

impl OwnedFixture<'_> {
    fn load<'a>(
        sandbox: &'a awman_test_support::TestSandbox,
        archive: &std::path::Path,
    ) -> OwnedFixture<'a> {
        let (tag, private_archive) =
            awman_test_support::apple_image::private_fixture(sandbox, archive);
        awman_test_support::apple_image::assert_absent(sandbox, "container", &tag);
        let owned = OwnedFixture { sandbox, tag };
        sandbox
            .command("container")
            .args(["image", "load", "--input"])
            .arg(private_archive)
            .run()
            .assert_success();
        owned
    }
}

impl Drop for OwnedFixture<'_> {
    fn drop(&mut self) {
        awman_test_support::apple_image::delete_and_verify(self.sandbox, "container", &self.tag);
    }
}

/// awman's Apple runtime reaches the service, reports an unknown image as
/// absent and lists running awman containers without error.
#[test]
#[cfg_attr(
    not(target_os = "macos"),
    ignore = "not-applicable: Apple Containers exist only on macOS"
)]
fn the_service_is_reachable_and_unknown_images_are_absent() {
    let mut sandbox =
        support::sandbox("apple::the_service_is_reachable_and_unknown_images_are_absent");
    let apple = sandbox.require::<AppleContainers>();
    sandbox.grant(&apple);
    let runtime = ContainerRuntime::apple_in(support::env_snapshot(&sandbox));

    runtime.availability().unwrap_or_else(|e| {
        panic!("BLOCKED[apple-containers]: the container service is not running: {e}")
    });
    assert!(
        runtime.display_name().contains("Apple"),
        "{}",
        runtime.display_name()
    );
    assert!(!runtime.image_exists("awman-boundary/unknown:none"));
    // `container run` can't map a name to the host, so none is promised.
    let address = awman::engine::agent_runtime::AgentRuntimeEngine::host_access_address(&runtime);
    assert_eq!(address.unwrap(), None);
    runtime
        .list_running_all()
        .unwrap_or_else(|e| panic!("listing awman containers failed: {e}"));
    sandbox.finish();
}

// The important native path is a real store export, validated by the production
// acquirer, followed by cache reuse. Recovery faults belong in the component
// transport contract; native validation never kills the operator's service.
#[cfg(target_os = "macos")]
#[test]
fn native_store_export_validates_content_and_reuses_the_cache() {
    use awman::data::config::image_source::{ImageSourceKind, ImageSourceSpec};
    use awman::data::oci_identity::OciPlatform;
    use awman::engine::oci::{
        AcquireLimits, AcquirePolicy, AcquireRequest, CachingAcquirer, DiskSpace, ImageAcquirer,
        RetryPolicy,
    };
    use awman_test_support::capability::GuestFixtures;
    use std::{path::Path, sync::Arc};
    struct Space;
    impl DiskSpace for Space {
        fn available(&self, _: &Path) -> Option<u64> {
            None
        }
    }
    let mut s =
        support::sandbox("apple::native_store_export_validates_content_and_reuses_the_cache");
    let apple = s.require::<AppleContainers>();
    s.grant(&apple);
    let fixture = s.require::<GuestFixtures>();
    let runtime = ContainerRuntime::apple_in(support::env_snapshot(&s));
    // Own cleanup before import: a partially successful load must not leak either.
    let image = OwnedFixture::load(&s, &fixture.paths["guest-oci-base"]);
    let acquirer = CachingAcquirer::new(
        &s.root().join("cache"),
        AcquireLimits::DEFAULT,
        support::env_snapshot(&s),
        Arc::new(Space),
    )
    .with_retry(RetryPolicy::NONE)
    .with_apple_transport(Some(Arc::new(awman_cli::NativeXpc)));
    let request = AcquireRequest {
        tag: image.tag.clone(),
        source: ImageSourceSpec::AppleStore { reference: None },
        platform: OciPlatform::host_linux(),
        policy: AcquirePolicy::IfMissing,
        registries: Default::default(),
    };
    let first = acquirer
        .acquire(&request, &mut |_| {})
        .expect("export through native XPC");
    let metadata = runtime
        .inspect_image(&image.tag)
        .expect("read the installed Apple version's inspection format")
        .expect("loaded fixture is present");
    assert!(!metadata.id.is_empty());
    if let Some(manifest) = metadata.manifest_digest {
        assert_eq!(manifest, first.identity.manifest_digest);
    }
    assert_eq!(first.identity.source, ImageSourceKind::AppleStore);
    assert!(first.bytes > 0 && first.archive.is_file());
    let tag = image.tag.clone();
    drop(image);
    assert!(!runtime.image_exists(&tag));
    let cached = acquirer
        .acquire(&request, &mut |_| {})
        .expect("validated cached bytes remain usable after source removal");
    assert_eq!(cached.identity, first.identity);
    assert_eq!(cached.archive, first.archive);
    s.finish();
}

/// WI 0045 backend acceptance on the Apple container service: two sibling
/// repositories and the project-owned setup mount, proved from inside real
/// containers. The pinned fixture image is not required to carry Git, so the
/// worktree proof checks the mounted Git metadata and writes.
#[test]
#[cfg_attr(
    not(target_os = "macos"),
    ignore = "not-applicable: Apple Containers exist only on macOS"
)]
fn a_two_repository_project_and_its_setup_mount_are_isolated_and_persistent() {
    use awman_test_support::capability::GuestFixtures;
    use awman_test_support::fixtures::RepoBuilder;
    let mut s = support::sandbox(
        "apple::a_two_repository_project_and_its_setup_mount_are_isolated_and_persistent",
    );
    let apple = s.require::<AppleContainers>();
    s.grant(&apple);
    let fixture = s.require::<GuestFixtures>();
    let runtime = ContainerRuntime::apple_in(support::env_snapshot(&s));
    let image = OwnedFixture::load(&s, &fixture.paths["guest-oci-base"]);
    let repo = |name: &str| {
        RepoBuilder::new(&s, name)
            .file("marker.txt", format!("{name}-marker\n"))
            .file("src/lib.rs", "// source\n")
            .init()
    };
    let (api, web) = (repo("api"), repo("web"));
    let api_worktree = api.worktree("api-run", "run-api");
    let web_worktree = web.worktree("web-run", "run-web");
    support::project_mounts::prove(&support::project_mounts::Proof {
        runtime: std::sync::Arc::new(runtime),
        env: support::env_snapshot(&s),
        image: &image.tag,
        api: api.path(),
        web: web.path(),
        worktrees: [&api_worktree, &web_worktree],
        git_in_image: false,
        builtin: false,
    });
    drop((api, web));
    drop(image);
    s.finish();
}

/// WI 0152: the same read-only proof against the Apple container service:
/// workspace writes fail inside the container; `/tmp`, `/awman/output`, a
/// mounted context directory and the agent home stay writable.
#[test]
#[cfg_attr(
    not(target_os = "macos"),
    ignore = "not-applicable: Apple Containers exist only on macOS"
)]
fn a_read_only_workspace_rejects_writes_while_scratch_output_context_and_home_stay_writable() {
    use awman_test_support::capability::GuestFixtures;
    let mut s = support::sandbox(
        "apple::a_read_only_workspace_rejects_writes_while_scratch_output_context_and_home_stay_writable",
    );
    let apple = s.require::<AppleContainers>();
    s.grant(&apple);
    let fixture = s.require::<GuestFixtures>();
    let runtime = ContainerRuntime::apple_in(support::env_snapshot(&s));
    let image = OwnedFixture::load(&s, &fixture.paths["guest-oci-base"]);
    support::read_only::prove(&support::read_only::Proof {
        runtime: std::sync::Arc::new(runtime),
        image: &image.tag,
        root: &s.root().join("read-only-proof"),
        builtin: false,
    });
    drop(image);
    s.finish();
}

/// WI 0142 §3a: the synthetic custom CLI proof against the Apple container
/// service. The CLI runs inside the container only.
#[test]
#[cfg_attr(
    not(target_os = "macos"),
    ignore = "not-applicable: Apple Containers exist only on macOS"
)]
fn a_custom_agent_without_project_declarations_reads_both_repositories_and_its_context() {
    use awman_test_support::capability::GuestFixtures;
    use awman_test_support::fixtures::RepoBuilder;
    let mut s = support::sandbox(
        "apple::a_custom_agent_without_project_declarations_reads_both_repositories_and_its_context",
    );
    let apple = s.require::<AppleContainers>();
    s.grant(&apple);
    let fixture = s.require::<GuestFixtures>();
    let runtime = ContainerRuntime::apple_in(support::env_snapshot(&s));
    let image = OwnedFixture::load(&s, &fixture.paths["guest-oci-base"]);
    let repo = |name: &str| {
        RepoBuilder::new(&s, name)
            .file("marker.txt", format!("{name}-marker\n"))
            .file("src/lib.rs", "// source\n")
            .init()
    };
    let (api, web) = (repo("api"), repo("web"));
    let api_worktree = api.worktree("api-run", "run-api");
    let web_worktree = web.worktree("web-run", "run-web");
    support::project_mounts::prove_custom_agent(&support::project_mounts::Proof {
        runtime: std::sync::Arc::new(runtime),
        env: support::env_snapshot(&s),
        image: &image.tag,
        api: api.path(),
        web: web.path(),
        worktrees: [&api_worktree, &web_worktree],
        git_in_image: false,
        builtin: false,
    });
    drop((api, web));
    drop(image);
    s.finish();
}

/// Exercise both writable and read-only views on the real Apple runtime.
#[test]
#[cfg_attr(
    not(target_os = "macos"),
    ignore = "not-applicable: Apple Containers exist only on macOS"
)]
fn writable_and_read_only_git_views_preserve_worktree_registration() {
    use awman_test_support::capability::GuestFixtures;
    let mut s =
        support::sandbox("apple::writable_and_read_only_git_views_preserve_worktree_registration");
    let apple = s.require::<AppleContainers>();
    s.grant(&apple);
    let fixture = s.require::<GuestFixtures>();
    let runtime = ContainerRuntime::apple_in(support::env_snapshot(&s));
    let image = OwnedFixture::load(&s, &fixture.paths["guest-oci-base"]);
    let proof = support::protected_git::Proof {
        sandbox: &s,
        runtime: std::sync::Arc::new(runtime),
        env: support::env_snapshot(&s),
        image: &image.tag,
        git_in_image: false,
        builtin: false,
    };
    support::protected_git::prove_main_session(&proof);
    support::protected_git::prove_linked_session(&proof);
    support::protected_git::prove_legacy_refusal(&proof);
    support::protected_git::prove_read_only_views(&proof);
    drop(image);
    s.finish();
}

/// WI 0148: host lock-and-rename replacement of a branch ref and the index
/// is seen by a running read-only Apple container without a failed open or
/// stale contents.
#[test]
#[cfg_attr(
    not(target_os = "macos"),
    ignore = "not-applicable: Apple Containers exist only on macOS"
)]
fn host_atomic_ref_and_index_replacement_is_seen_by_a_running_container() {
    use awman_test_support::capability::GuestFixtures;
    let mut s = support::sandbox(
        "apple::host_atomic_ref_and_index_replacement_is_seen_by_a_running_container",
    );
    let apple = s.require::<AppleContainers>();
    s.grant(&apple);
    let fixture = s.require::<GuestFixtures>();
    let runtime = ContainerRuntime::apple_in(support::env_snapshot(&s));
    let image = OwnedFixture::load(&s, &fixture.paths["guest-oci-base"]);
    support::protected_git::prove_host_replacement_coherence(&support::protected_git::Proof {
        sandbox: &s,
        runtime: std::sync::Arc::new(runtime),
        env: support::env_snapshot(&s),
        image: &image.tag,
        git_in_image: false,
        builtin: false,
    });
    drop(image);
    s.finish();
}

/// #191: cancelling or killing a real agent stops and removes its container
/// and reports no failure, also when it ignores SIGTERM, and a container that
/// is gone is stopped (shared proof: `support::stop`).
#[tokio::test(flavor = "multi_thread")]
#[cfg_attr(
    not(target_os = "macos"),
    ignore = "not-applicable: Apple Containers exist only on macOS"
)]
async fn cancelling_or_killing_an_agent_stops_and_removes_its_container() {
    use awman_test_support::capability::GuestFixtures;
    let mut s =
        support::sandbox("apple::cancelling_or_killing_an_agent_stops_and_removes_its_container");
    let apple = s.require::<AppleContainers>();
    s.grant(&apple);
    let fixture = s.require::<GuestFixtures>();
    let image = OwnedFixture::load(&s, &fixture.paths["guest-oci-base"]);
    support::stop::prove(&support::stop::Proof {
        runtime: std::sync::Arc::new(ContainerRuntime::apple_in(support::env_snapshot(&s))),
        image: &image.tag,
        grace: std::time::Duration::from_secs(5),
        name: format!("awman-boundary-stop-{}", std::process::id()),
    })
    .await;
    drop(image);
    s.finish();
}
