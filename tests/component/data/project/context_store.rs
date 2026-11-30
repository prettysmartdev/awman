//! Project context identity, storage and prompt data (Layer 0).
use crate::support;
use awman::data::{
    config::{overlays::OverlayPermission, EnvSnapshot},
    context::*,
    fs::context_dirs::ContextDirResolver,
    project::*,
};
use awman_test_support::TestSandbox;
use std::sync::atomic::AtomicBool;

fn project(store: &ProjectStore, sandbox: &TestSandbox, name: &str) -> ProjectRecord {
    let root = sandbox.work().join("shared");
    std::fs::create_dir_all(&root).unwrap();
    let binding = RepoBinding {
        id: RepoBindingId::new(),
        slug: RepoSlug::parse("shared").unwrap(),
        source: BindingSource::Local {
            root: root.canonicalize().unwrap(),
        },
        mount_scope: BindingMountScope::Directory,
    };
    store
        .create(NewProject {
            name: ProjectName::parse(name).unwrap(),
            primary_repo_id: binding.id,
            repos: vec![binding],
            setup_source: SetupSource::PrimaryRepo,
            default_agent: None,
        })
        .unwrap()
}

#[test]
fn configured_context_homes_hold_one_directory_per_project_id() {
    let s = support::sandbox(
        "data::project::context_store::configured_context_homes_hold_one_directory_per_project_id",
    );
    let configured = s.work().join("configured-home");
    let xdg = s.work().join("xdg-data");
    std::fs::create_dir_all(&configured).unwrap();
    std::fs::create_dir_all(&xdg).unwrap();
    let id = ProjectId::new();
    let other = ProjectId::new();
    for (variable, value, home) in [
        ("AWMAN_HOME", &configured, configured.clone()),
        ("XDG_DATA_HOME", &xdg, xdg.join("awman")),
    ] {
        let env = EnvSnapshot::with_overrides([(variable, value.to_string_lossy().into_owned())]);
        let resolver = ContextDirResolver::from_env(&env).unwrap();
        let expected = resolver
            .awman_home()
            .join("context/project")
            .join(id.to_string());
        assert_eq!(resolver.project_dir(id), expected, "{variable}");
        assert!(
            resolver.awman_home().ends_with(home.file_name().unwrap()),
            "{variable}"
        );
        assert_ne!(resolver.project_dir(id), resolver.project_dir(other));
        assert_ne!(resolver.project_dir(id), resolver.global_dir());
        assert!(!resolver
            .project_dir(id)
            .starts_with(resolver.awman_home().join("context/repo")));
    }
    s.finish();
}

#[test]
fn project_stores_are_isolated_bounded_and_outlive_the_project() {
    let s = support::sandbox(
        "data::project::context_store::project_stores_are_isolated_bounded_and_outlive_the_project",
    );
    let env = EnvSnapshot::with_overrides([(
        "AWMAN_HOME",
        s.awman_home().to_string_lossy().into_owned(),
    )]);
    let projects = ProjectStore::from_env(&env).unwrap();
    let first = project(&projects, &s, "Payments");
    let second = project(&projects, &s, "Search");
    let resolver = ContextDirResolver::from_env(&env).unwrap();
    let one = ProjectContextStore::open(&resolver, first.metadata.id).unwrap();
    let two = ProjectContextStore::open(&resolver, second.metadata.id).unwrap();
    assert!(!one.dir().exists(), "opening creates nothing");
    assert_eq!(ContextLimits::PROJECT, ContextLimits::REPO);
    let cancelled = AtomicBool::new(false);
    let notes = ContextRelPath::parse("decisions.md").unwrap();
    if cfg!(unix) {
        one.write(&notes, b"keep", &Precondition::None).unwrap();
        assert!(two.list(&cancelled).unwrap().is_empty());
        assert!(matches!(two.read(&notes), Err(ContextStoreError::NotFound)));
        let oversized = vec![0; ContextLimits::PROJECT.max_file_bytes as usize + 1];
        assert!(matches!(
            one.write(&notes, &oversized, &Precondition::None),
            Err(ContextStoreError::TooLarge(_))
        ));
    } else {
        std::fs::create_dir_all(one.dir()).unwrap();
        std::fs::write(one.dir().join("decisions.md"), b"keep").unwrap();
    }

    // Binding removal is a metadata edit of the same ID; deletion removes the
    // project folder. Neither moves or removes the context.
    projects.delete(first.metadata.id, &first.revision).unwrap();
    assert!(!first.dir.exists());
    assert_eq!(
        ProjectContextStore::open(&resolver, first.metadata.id)
            .unwrap()
            .read(&notes)
            .unwrap()
            .0,
        b"keep"
    );
    let recreated = project(&projects, &s, "Payments");
    assert_ne!(
        resolver.project_dir(recreated.metadata.id),
        resolver.project_dir(first.metadata.id),
        "a reused name does not inherit another project's knowledge"
    );
    s.finish();
}

#[cfg(unix)]
#[test]
fn symlinked_project_context_paths_are_refused() {
    let s = support::sandbox(
        "data::project::context_store::symlinked_project_context_paths_are_refused",
    );
    let resolver = ContextDirResolver::at_home(s.awman_home());
    let id = ProjectId::new();
    let outside = s.work().join("outside");
    std::fs::create_dir_all(&outside).unwrap();
    let dir = resolver.project_dir(id);
    std::fs::create_dir_all(dir.parent().unwrap()).unwrap();
    std::os::unix::fs::symlink(&outside, &dir).unwrap();
    assert!(ProjectContextStore::open(&resolver, id).is_err());
    // The shared parent being replaced is refused too.
    std::fs::remove_file(&dir).unwrap();
    std::fs::remove_dir(dir.parent().unwrap()).unwrap();
    std::os::unix::fs::symlink(&outside, dir.parent().unwrap()).unwrap();
    assert!(ProjectContextStore::open(&resolver, id).is_err());
    s.finish();
}

#[test]
fn frozen_repository_identities_round_trip_and_refuse_unsafe_values() {
    let s = support::sandbox(
        "data::project::context_store::frozen_repository_identities_round_trip_and_refuse_unsafe_values",
    );
    let resolver = ContextDirResolver::at_home(s.awman_home());
    let binding = RepoBindingId::new();
    let dir = resolver.repo_dir(Some("https://github.com/acme/api.git"), &s.work());
    let mut identities = RepoContextIdentities::default();
    identities.insert(&resolver, binding, &dir).unwrap();
    for outside in [
        resolver.global_dir(),
        resolver.project_dir(ProjectId::new()),
        resolver.awman_home().join("context/repo"),
        s.work().to_path_buf(),
    ] {
        assert!(
            identities.insert(&resolver, binding, &outside).is_err(),
            "{}",
            outside.display()
        );
    }
    let map = identities.to_map();
    assert_eq!(
        map.values().collect::<Vec<_>>(),
        vec!["repo/acme/api"],
        "no host path is stored"
    );
    let decoded = RepoContextIdentities::from_map(&map).unwrap();
    assert_eq!(decoded.dir(&resolver, binding).unwrap(), Some(dir));
    assert_eq!(decoded.dir(&resolver, RepoBindingId::new()).unwrap(), None);
    let key = map.keys().next().unwrap().clone();
    for value in [
        "",
        "repo",
        "repo/",
        "repo/../global",
        "repo/./a",
        "repo//a",
        "/repo/a",
        "global",
        "project/x",
        "repo/a\\b",
    ] {
        let bad = [(key.clone(), value.to_string())].into_iter().collect();
        assert!(RepoContextIdentities::from_map(&bad).is_err(), "{value:?}");
    }
    for bad_key in ["", "repo:", "repo:not-a-uuid", "project:x"] {
        let bad = [(bad_key.to_string(), "repo/a/b".to_string())]
            .into_iter()
            .collect();
        assert!(
            RepoContextIdentities::from_map(&bad).is_err(),
            "{bad_key:?}"
        );
    }
    s.finish();
}

#[test]
fn guidance_names_only_mounted_paths_and_their_access() {
    let alone = project_context_guidance(OverlayPermission::ReadWrite, false);
    assert!(alone.contains("/awman/context/project (read-write)"));
    assert!(!alone.contains("/awman/context/repo"));
    assert!(alone.contains("SHOULD record"));
    let both = project_context_guidance(OverlayPermission::ReadOnly, true);
    assert!(both.contains("/awman/context/project (read-only)"));
    assert!(both.contains("/awman/context/repo"));
    assert!(both.contains("do not attempt to write"));
    assert!(!both.contains("SHOULD record"));

    assert!(secondary_repo_context_guidance(&[]).is_empty());
    let map = secondary_repo_context_guidance(&[
        (
            RepoSlug::parse("web").unwrap(),
            OverlayPermission::ReadWrite,
        ),
        (
            RepoSlug::parse("docs.v2").unwrap(),
            OverlayPermission::ReadOnly,
        ),
    ]);
    assert!(map.contains("\n- \"web\" → \"/awman/context/repos/web\" (rw)"));
    assert!(map.contains("\n- \"docs.v2\" → \"/awman/context/repos/docs.v2\" (ro)"));
}
