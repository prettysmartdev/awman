use super::*;
use crate::data::config::effective::{MountedRepoPolicy, ProjectLayer};
use crate::data::config::overrides::ConfigOverrides;
use crate::data::message::RecordingMessageSink;
use crate::data::project::{ProjectId, ProjectRevision, RepoSlug, SetupSource};

use WorkspaceExclusionKind::{Directory, File};

fn ws(dirs: &[&str], files: &[&str]) -> Option<WorkspaceConfig> {
    Some(WorkspaceConfig {
        excluded_dirs: Some(dirs.iter().map(|s| s.to_string()).collect()),
        excluded_files: Some(files.iter().map(|s| s.to_string()).collect()),
    })
}

fn file_with(dirs: &[&str], files: &[&str]) -> ConfigFile {
    ConfigFile {
        workspace: ws(dirs, files),
        ..Default::default()
    }
}

/// A checkout directory with the given existing directories and files.
fn checkout(base: &Path, name: &str, dirs: &[&str], files: &[&str]) -> PathBuf {
    let root = base.join(name);
    std::fs::create_dir_all(&root).unwrap();
    for d in dirs {
        std::fs::create_dir_all(root.join(d)).unwrap();
    }
    for f in files {
        let path = root.join(f);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, "x").unwrap();
    }
    root.canonicalize().unwrap()
}

struct Project {
    layers: ConfigLayers,
    api: RepoBindingId,
    web: RepoBindingId,
    api_root: PathBuf,
    web_root: PathBuf,
}

impl Project {
    fn mounts(&self) -> Vec<WorkspaceExclusionMount> {
        vec![self.mount(self.api), self.mount(self.web)]
    }
    fn mount(&self, binding: RepoBindingId) -> WorkspaceExclusionMount {
        let (root, slug) = if binding == self.api {
            (&self.api_root, "api")
        } else {
            (&self.web_root, "web")
        };
        WorkspaceExclusionMount::repository(
            binding,
            root,
            format!("/workspace/repos/{slug}"),
            WorkspaceAccess::ReadWrite,
        )
    }
}

/// The work item's example: global `node_modules`, `api` adds `vendor`,
/// `web` adds `node_modules` and `.next`, the project adds `node_modules`
/// and `dist`. `kind` selects whether the entries are dirs or files.
fn example(base: &Path, kind: WorkspaceExclusionKind, setup: SetupSource) -> Project {
    let on_disk = ["node_modules", "vendor", ".next", "dist"];
    let (dirs, files): (&[&str], &[&str]) = match kind {
        Directory => (&on_disk, &[]),
        File => (&[], &on_disk),
    };
    let api_root = checkout(base, "api", dirs, files);
    let web_root = checkout(base, "web", dirs, files);
    let layer = |entries: &[&str]| match kind {
        Directory => file_with(entries, &[]),
        File => file_with(&[], entries),
    };
    let api = RepoBindingId::new();
    let web = RepoBindingId::new();
    let mut layers = ConfigLayers {
        global: layer(&["node_modules"]),
        ..Default::default()
    };
    layers.project = Some(ProjectLayer {
        file: layer(&["node_modules", "dist"]),
        path: base.join("project/config.json"),
        root: base.join("project"),
        project_id: ProjectId::new(),
        revision: ProjectRevision::of_bytes(b"test"),
        setup_source: setup,
    });
    layers.mounted_repos = vec![
        MountedRepoPolicy {
            binding: api,
            slug: RepoSlug::parse("api").unwrap(),
            root: api_root.clone(),
            file: layer(&["vendor"]),
        },
        MountedRepoPolicy {
            binding: web,
            slug: RepoSlug::parse("web").unwrap(),
            root: web_root.clone(),
            file: layer(&["node_modules", ".next"]),
        },
    ];
    // The loader also copies the primary's file into the merged repo layer;
    // planning must ignore it.
    layers.repo = layers.mounted_repos[0].file.clone();
    Project {
        layers,
        api,
        web,
        api_root,
        web_root,
    }
}

fn declarations(layers: &ConfigLayers) -> WorkspaceExclusionDeclarations {
    WorkspaceExclusionDeclarations::from_layers(
        layers,
        Some(Path::new("/home/u/.awman/config.json")),
        None,
    )
    .unwrap()
}

fn resolve(
    decl: &WorkspaceExclusionDeclarations,
    mounts: &[WorkspaceExclusionMount],
    overlays: &[SourcedOverlay],
    cwd: &Path,
) -> Result<WorkspaceExclusionResolution, WorkspaceExclusionPlanError> {
    resolve_workspace_exclusions(WorkspaceExclusionRequest {
        declarations: decl,
        mounts,
        overlays,
        invoking_cwd: cwd,
    })
}

fn rels(plan: &WorkspaceExclusionPlan) -> Vec<&str> {
    plan.targets()
        .iter()
        .map(|t| t.relative().as_str())
        .collect()
}

#[test]
fn two_repository_example_resolves_per_mount_in_order_for_dirs_and_files() {
    for kind in [Directory, File] {
        let base = tempfile::tempdir().unwrap();
        let p = example(base.path(), kind, SetupSource::PrimaryRepo);
        let decl = declarations(&p.layers);
        let resolution = resolve(&decl, &p.mounts(), &[], base.path()).unwrap();
        let plans = resolution.plans();
        assert_eq!(plans.len(), 2);
        assert_eq!(plans[0].binding(), Some(p.api));
        assert_eq!(rels(&plans[0]), ["node_modules", "vendor", "dist"]);
        assert_eq!(plans[1].binding(), Some(p.web));
        assert_eq!(rels(&plans[1]), ["node_modules", ".next", "dist"]);
        let web_nm = &plans[1].targets()[0];
        assert_eq!(web_nm.kind(), kind);
        assert!(web_nm.present());
        assert_eq!(
            web_nm.guest_target(),
            Path::new("/workspace/repos/web/node_modules")
        );
        assert_eq!(
            web_nm
                .sources()
                .iter()
                .map(|s| (s.layer, s.binding))
                .collect::<Vec<_>>(),
            [
                (Layer::Global, None),
                (Layer::Repo, Some(p.web)),
                (Layer::Project, None)
            ]
        );
        assert_eq!(
            web_nm.sources()[1].file.as_deref(),
            Some(p.web_root.join(".awman/config.json").as_path())
        );
        assert_eq!(
            plans[0].host_target(web_nm),
            p.api_root.join("node_modules")
        );
        assert!(resolution.warnings().is_empty());
        for plan in plans {
            plan.verify_sources().unwrap();
        }
    }
}

#[test]
fn setup_mode_and_primary_choice_do_not_change_per_repository_rules() {
    let base = tempfile::tempdir().unwrap();
    let reference = example(base.path(), Directory, SetupSource::PrimaryRepo);
    let expected: Vec<Vec<String>> = resolve(
        &declarations(&reference.layers),
        &reference.mounts(),
        &[],
        base.path(),
    )
    .unwrap()
    .plans()
    .iter()
    .map(|p| rels(p).into_iter().map(String::from).collect())
    .collect();
    for setup in [SetupSource::PrimaryRepo, SetupSource::Project] {
        for primary in 0..2 {
            let mut p = example(base.path(), Directory, setup);
            // Switching the primary changes only the merged repo layer.
            p.layers.repo = if setup == SetupSource::Project {
                ConfigFile::default()
            } else {
                p.layers.mounted_repos[primary].file.clone()
            };
            let got: Vec<Vec<String>> =
                resolve(&declarations(&p.layers), &p.mounts(), &[], base.path())
                    .unwrap()
                    .plans()
                    .iter()
                    .map(|p| rels(p).into_iter().map(String::from).collect())
                    .collect();
            assert_eq!(got, expected, "{setup:?} primary {primary}");
        }
    }
}

#[test]
fn a_selected_subset_keeps_every_declaration_but_plans_only_selected_mounts() {
    let base = tempfile::tempdir().unwrap();
    let p = example(base.path(), Directory, SetupSource::Project);
    let decl = declarations(&p.layers);
    let resolution = resolve(&decl, &[p.mount(p.web)], &[], base.path()).unwrap();
    assert_eq!(resolution.plans().len(), 1);
    assert_eq!(resolution.plans()[0].binding(), Some(p.web));
    assert_eq!(
        rels(&resolution.plans()[0]),
        ["node_modules", ".next", "dist"]
    );
    // The omitted repository's rules stay in the invocation declarations.
    assert_eq!(
        decl.repo(Some(p.api)).unwrap().entries(Directory)[0].as_str(),
        "vendor"
    );
}

#[test]
fn duplicates_keep_first_position_and_all_sources_within_and_across_layers() {
    let base = tempfile::tempdir().unwrap();
    let root = checkout(base.path(), "repo", &["a", "b"], &[]);
    let mut layers = ConfigLayers {
        global: file_with(&["a", "a"], &[]),
        repo: file_with(&["b", "a", "b"], &[]),
        ..Default::default()
    };
    layers.set = ConfigOverrides::new(vec![(
        EXCLUDED_DIRS_KEY.into(),
        serde_json::json!(["c", "a"]),
    )]);
    layers.env = ConfigOverrides::new(vec![(EXCLUDED_DIRS_KEY.into(), serde_json::Value::Null)]);
    let decl = WorkspaceExclusionDeclarations::from_layers(&layers, None, Some(&root)).unwrap();
    assert_eq!(decl.global().unwrap().entries(Directory).len(), 1);
    let mount = WorkspaceExclusionMount::default_mount(&root, &root, WorkspaceAccess::ReadWrite);
    let resolution = resolve(&decl, &[mount], &[], &root).unwrap();
    let plan = &resolution.plans()[0];
    assert_eq!(plan.binding(), None);
    assert_eq!(rels(plan), ["a", "b", "c"]);
    let layers_of =
        |t: &WorkspaceExclusionTarget| t.sources().iter().map(|s| s.layer).collect::<Vec<_>>();
    assert_eq!(
        layers_of(&plan.targets()[0]),
        [Layer::Global, Layer::Repo, Layer::Set]
    );
    assert_eq!(layers_of(&plan.targets()[1]), [Layer::Repo]);
    assert!(!plan.targets()[2].present());
    assert_eq!(
        plan.targets()[1].sources()[0].file.as_deref(),
        Some(root.join(".awman/config.json").as_path())
    );
}

#[test]
fn empty_lists_resets_and_no_config_leave_the_launch_unchanged() {
    let base = tempfile::tempdir().unwrap();
    let root = checkout(base.path(), "repo", &["node_modules"], &[]);
    let mut layers = ConfigLayers {
        global: file_with(&[], &[]),
        repo: file_with(&[], &[]),
        ..Default::default()
    };
    layers.set = ConfigOverrides::new(vec![(EXCLUDED_FILES_KEY.into(), serde_json::Value::Null)]);
    let decl = declarations(&layers);
    assert!(decl.is_empty());
    let overlay = sourced(
        &root.join("node_modules"),
        "/mnt/x",
        OverlaySource::GlobalConfig,
    );
    let mount = WorkspaceExclusionMount::default_mount(&root, &root, WorkspaceAccess::ReadWrite);
    let resolution = resolve(&decl, &[mount], &[overlay], &root).unwrap();
    assert!(resolution.plans().is_empty());
    assert!(resolution.warnings().is_empty());
    assert!(resolution.suppressed().is_empty());
    assert_eq!(resolution.directories().len(), 1);
    assert_eq!(workspace_exclusion_identity(resolution.plans()), None);
}

#[test]
fn unmatched_global_entries_are_silent_while_repository_rules_apply_when_missing() {
    let base = tempfile::tempdir().unwrap();
    let root = checkout(base.path(), "repo", &[], &[]);
    let layers = ConfigLayers {
        global: file_with(&["node_modules", "deep/missing"], &[".env"]),
        ..Default::default()
    };
    let decl = declarations(&layers);
    let mount =
        WorkspaceExclusionMount::default_mount(&root, "/workspace", WorkspaceAccess::ReadWrite);
    // An overlay that would conflict with the absent global path survives.
    let overlay = sourced(
        &root.join("node_modules"),
        "/workspace/node_modules",
        OverlaySource::RepoConfig,
    );
    let mut sink = RecordingMessageSink::new();
    let resolution = resolve(
        &decl,
        std::slice::from_ref(&mount),
        std::slice::from_ref(&overlay),
        &root,
    )
    .unwrap();
    resolution.report_warnings(&mut sink);
    assert!(resolution.plans().is_empty());
    assert!(sink.all().is_empty());
    assert_eq!(resolution.directories().len(), 1);

    let layers = ConfigLayers {
        global: file_with(&["node_modules"], &[]),
        repo: file_with(&["dist"], &[]),
        ..Default::default()
    };
    let resolution = resolve(&declarations(&layers), &[mount], &[], &root).unwrap();
    let plan = &resolution.plans()[0];
    assert_eq!(rels(plan), ["dist"]);
    assert!(!plan.targets()[0].present());
    assert_eq!(
        plan.targets()[0].guest_target(),
        Path::new("/workspace/dist")
    );
}

#[test]
fn global_entries_resolve_from_the_mount_root_not_the_working_directory() {
    let base = tempfile::tempdir().unwrap();
    let root = checkout(
        base.path(),
        "repo",
        &["app/node_modules", "node_modules"],
        &[],
    );
    let layers = ConfigLayers {
        global: file_with(&["app/node_modules"], &[]),
        ..Default::default()
    };
    let decl = declarations(&layers);
    let mount =
        WorkspaceExclusionMount::default_mount(&root, "/workspace", WorkspaceAccess::ReadWrite);
    let from_root = resolve(&decl, std::slice::from_ref(&mount), &[], &root).unwrap();
    let from_sub = resolve(&decl, std::slice::from_ref(&mount), &[], &root.join("app")).unwrap();
    assert_eq!(from_root.plans(), from_sub.plans());
    assert_eq!(
        from_sub.plans()[0].targets()[0].guest_target(),
        Path::new("/workspace/app/node_modules")
    );
    // A relative overlay host resolves against the invoking directory.
    let overlay = SourcedOverlay {
        overlay: TypedOverlay::Directory(DirectorySpec {
            host: "node_modules".into(),
            container: "/mnt/deps".into(),
            permission: OverlayPermission::ReadOnly,
        }),
        sources: vec![origin(OverlaySource::GlobalConfig)],
    };
    let sub = resolve(
        &decl,
        std::slice::from_ref(&mount),
        std::slice::from_ref(&overlay),
        &root.join("app"),
    )
    .unwrap();
    assert_eq!(sub.suppressed().len(), 1);
    let top = resolve(&decl, std::slice::from_ref(&mount), &[overlay], &root).unwrap();
    assert!(top.suppressed().is_empty());
}

fn origin(source: OverlaySource) -> OverlayOrigin {
    OverlayOrigin {
        source,
        binding: None,
        file: None,
    }
}

fn sourced(host: &Path, guest: &str, source: OverlaySource) -> SourcedOverlay {
    SourcedOverlay {
        overlay: TypedOverlay::Directory(DirectorySpec {
            host: host.display().to_string(),
            container: guest.into(),
            permission: OverlayPermission::ReadWrite,
        }),
        sources: vec![origin(source)],
    }
}

/// Default session at host `/foo` (guest spelled the same), `bar` excluded
/// by the given layer.
fn foo_bar(
    base: &Path,
    layer: Layer,
) -> (
    PathBuf,
    WorkspaceExclusionDeclarations,
    WorkspaceExclusionMount,
) {
    let root = checkout(base, "foo", &["bar", "other"], &["bar-file"]);
    let mut layers = ConfigLayers::default();
    let file = file_with(&["bar"], &["bar-file"]);
    match layer {
        Layer::Global => layers.global = file,
        Layer::Repo => layers.repo = file,
        _ => unreachable!(),
    }
    let decl = WorkspaceExclusionDeclarations::from_layers(&layers, None, Some(&root)).unwrap();
    let mount = WorkspaceExclusionMount::default_mount(&root, &root, WorkspaceAccess::ReadWrite);
    (root, decl, mount)
}

fn one_warning(resolution: &WorkspaceExclusionResolution) -> UserMessage {
    let mut sink = RecordingMessageSink::new();
    resolution.report_warnings(&mut sink);
    let all = sink.all();
    assert_eq!(all.len(), 1, "{all:?}");
    assert_eq!(all[0].level, MessageLevel::Warning);
    all[0].clone()
}

#[test]
fn an_explicit_overlay_overrides_the_exclusion_for_this_launch_with_one_warning() {
    let base = tempfile::tempdir().unwrap();
    let (root, decl, mount) = foo_bar(base.path(), Layer::Repo);
    let guest = root.join("bar").display().to_string();
    // Also declared in config: the explicit request still wins.
    let mut overlay = sourced(&root.join("bar"), &guest, OverlaySource::RepoConfig);
    overlay.sources.push(origin(OverlaySource::Cli));
    let resolution = resolve(&decl, std::slice::from_ref(&mount), &[overlay], &root).unwrap();
    let message = one_warning(&resolution);
    assert!(
        message.text.contains("for this launch only"),
        "{}",
        message.text
    );
    assert!(message.text.contains(&guest), "{}", message.text);
    assert!(message.text.contains("command line"), "{}", message.text);
    assert_eq!(
        resolution.warnings()[0].decision(),
        ExclusionDecision::ExplicitOverride
    );
    // Only the conflicting target is overridden; the sibling rule stays.
    assert_eq!(rels(&resolution.plans()[0]), ["bar-file"]);
    assert_eq!(resolution.directories().len(), 1);
    assert!(resolution.suppressed().is_empty());

    // The next launch without the flag honors the saved exclusion again.
    let config_only = sourced(&root.join("bar"), &guest, OverlaySource::RepoConfig);
    let next = resolve(&decl, &[mount], &[config_only], &root).unwrap();
    assert_eq!(rels(&next.plans()[0]), ["bar", "bar-file"]);
    assert_eq!(
        next.warnings()[0].decision(),
        ExclusionDecision::ConfiguredOverlaySkipped
    );
}

#[test]
fn a_configured_overlay_in_the_same_file_is_skipped_with_one_warning() {
    let base = tempfile::tempdir().unwrap();
    let (root, decl, mount) = foo_bar(base.path(), Layer::Repo);
    let guest = root.join("bar").display().to_string();
    let mut overlay = sourced(&root.join("bar"), &guest, OverlaySource::RepoConfig);
    overlay.sources[0].file = Some(root.join(".awman/config.json"));
    let resolution = resolve(&decl, &[mount], &[overlay], &root).unwrap();
    let message = one_warning(&resolution);
    assert!(
        message.text.contains("Skipped configured overlay"),
        "{}",
        message.text
    );
    assert!(
        message.text.contains("repository config"),
        "{}",
        message.text
    );
    assert!(
        message.text.contains("workspace.excludedDirs"),
        "{}",
        message.text
    );
    assert_eq!(rels(&resolution.plans()[0]), ["bar", "bar-file"]);
    assert!(resolution.directories().is_empty());
    assert_eq!(resolution.suppressed().len(), 1);
    let mut specs = vec![
        DirectorySpec {
            host: root.join("bar").display().to_string(),
            container: guest.clone(),
            permission: OverlayPermission::ReadWrite,
        },
        DirectorySpec {
            host: root.join("other").display().to_string(),
            container: "/mnt/other".into(),
            permission: OverlayPermission::ReadOnly,
        },
    ];
    resolution.retain_surviving(&mut specs, &root);
    assert_eq!(specs.len(), 1);
    assert_eq!(specs[0].container, "/mnt/other");
}

#[test]
fn configured_overlays_from_other_files_are_skipped_in_either_order() {
    for (exclusion_layer, overlay_source) in [
        (Layer::Global, OverlaySource::RepoConfig),
        (Layer::Repo, OverlaySource::GlobalConfig),
        (Layer::Repo, OverlaySource::ProjectConfig),
        (Layer::Global, OverlaySource::SetFlag),
        (Layer::Repo, OverlaySource::WorkflowEntry),
    ] {
        let base = tempfile::tempdir().unwrap();
        let (root, decl, mount) = foo_bar(base.path(), exclusion_layer);
        let overlay = sourced(&root.join("bar"), "/mnt/bar", overlay_source);
        let resolution = resolve(&decl, &[mount], &[overlay], &root).unwrap();
        one_warning(&resolution);
        assert_eq!(
            resolution.warnings()[0].decision(),
            ExclusionDecision::ConfiguredOverlaySkipped,
            "{exclusion_layer:?} {overlay_source:?}"
        );
        assert_eq!(rels(&resolution.plans()[0]), ["bar", "bar-file"]);
        assert!(resolution.directories().is_empty());
    }
}

#[test]
fn guest_coverage_and_ancestor_or_descendant_overlaps_conflict() {
    let base = tempfile::tempdir().unwrap();
    let (root, decl, mount) = foo_bar(base.path(), Layer::Repo);
    let outside = checkout(base.path(), "elsewhere", &["deps"], &[]);
    let bar = root.join("bar").display().to_string();
    for (host, guest) in [
        // Covers the guest target from an unrelated host directory.
        (outside.clone(), bar.clone()),
        // Mounts into the excluded guest directory.
        (outside.clone(), format!("{bar}/cache")),
        // Exposes a descendant of the excluded host directory elsewhere.
        (root.join("bar/inner"), "/mnt/inner".to_string()),
        // Exposes an ancestor of the excluded host directory.
        (root.clone(), "/mnt/all".to_string()),
    ] {
        let overlay = sourced(&host, &guest, OverlaySource::GlobalConfig);
        let resolution = resolve(&decl, std::slice::from_ref(&mount), &[overlay], &root).unwrap();
        // `/mnt/all` exposes both targets: one warning per target.
        let expected = if guest == "/mnt/all" { 2 } else { 1 };
        assert_eq!(resolution.warnings().len(), expected, "{host:?} {guest}");
        assert_eq!(resolution.suppressed().len(), 1);
    }
    let unrelated = sourced(&outside, "/mnt/deps", OverlaySource::GlobalConfig);
    let resolution = resolve(&decl, &[mount], &[unrelated], &root).unwrap();
    assert!(resolution.warnings().is_empty());
    assert_eq!(resolution.directories().len(), 1);
}

#[test]
fn a_mapping_matching_on_both_sides_or_from_duplicate_sources_warns_once() {
    let base = tempfile::tempdir().unwrap();
    let (root, decl, mount) = foo_bar(base.path(), Layer::Repo);
    let bar = root.join("bar");
    let a = sourced(
        &bar,
        &bar.display().to_string(),
        OverlaySource::GlobalConfig,
    );
    let b = sourced(
        &bar,
        &format!("{}/", bar.display()),
        OverlaySource::ProjectConfig,
    );
    let resolution = resolve(&decl, &[mount], &[a.clone(), b, a], &root).unwrap();
    one_warning(&resolution);
    assert_eq!(resolution.warnings()[0].overlay().sources().len(), 2);
}

#[test]
fn an_explicit_partial_grant_keeps_the_shadow_and_records_the_exact_exception() {
    let base = tempfile::tempdir().unwrap();
    let (root, decl, mount) = foo_bar(base.path(), Layer::Global);
    let outside = checkout(base.path(), "elsewhere", &[], &[]);
    let inside = format!("{}/cache", root.join("bar").display());
    let overlay = sourced(&outside, &inside, OverlaySource::Cli);
    let resolution = resolve(&decl, std::slice::from_ref(&mount), &[overlay], &root).unwrap();
    one_warning(&resolution);
    let bar = &resolution.plans()[0].targets()[0];
    assert_eq!(bar.relative().as_str(), "bar");
    assert_eq!(bar.exceptions().len(), 1);
    assert_eq!(bar.exceptions()[0].guest(), Path::new(&inside));
    assert_eq!(resolution.directories(), bar.exceptions());

    // Explicit host-only exposure: the exclusion stays at its guest path.
    let exposure = sourced(&root.join("bar"), "/mnt/bar", OverlaySource::Cli);
    let resolution = resolve(&decl, std::slice::from_ref(&mount), &[exposure], &root).unwrap();
    one_warning(&resolution);
    assert_eq!(resolution.plans()[0].targets()[0].exceptions().len(), 1);

    // Nothing can be mounted inside an excluded file.
    let into_file = sourced(
        &outside,
        &format!("{}/x", root.join("bar-file").display()),
        OverlaySource::Cli,
    );
    let err = resolve(&decl, &[mount], &[into_file], &root).unwrap_err();
    assert!(
        matches!(err, WorkspaceExclusionPlanError::Overlay { .. }),
        "{err}"
    );
}

#[test]
fn contradictory_kinds_are_refused_naming_key_path_scope_and_binding() {
    let base = tempfile::tempdir().unwrap();
    let mut p = example(base.path(), Directory, SetupSource::Project);
    p.layers.project.as_mut().unwrap().file = file_with(&[], &[".next"]);
    let decl = declarations(&p.layers);
    let err = resolve(&decl, &[p.mount(p.web)], &[], base.path()).unwrap_err();
    let text = err.to_string();
    assert!(text.contains("workspace.excludedFiles"), "{text}");
    assert!(text.contains("`.next`"), "{text}");
    assert!(text.contains("project scope"), "{text}");
    assert!(text.contains("already excluded as a directory"), "{text}");
    assert!(text.contains(&p.web.to_string()), "{text}");
    assert!(err.is_refusal());
    // In `api` the project's file entry meets an existing directory.
    let err = resolve(&decl, &[p.mount(p.api)], &[], base.path()).unwrap_err();
    let text = err.to_string();
    assert!(text.contains("is a directory"), "{text}");
    assert!(text.contains(&p.api.to_string()), "{text}");

    // A file cannot contain another target.
    let root = checkout(base.path(), "single", &[], &[]);
    let layers = ConfigLayers {
        repo: file_with(&["cfg/inner"], &["cfg"]),
        ..Default::default()
    };
    let mount =
        WorkspaceExclusionMount::default_mount(&root, "/workspace", WorkspaceAccess::ReadWrite);
    let err = resolve(
        &declarations(&layers),
        std::slice::from_ref(&mount),
        &[],
        &root,
    )
    .unwrap_err();
    assert!(err.to_string().contains("excluded as a file"), "{err}");

    // The declared kind must match what exists.
    let root = checkout(base.path(), "kinds", &["dist"], &[]);
    let layers = ConfigLayers {
        repo: file_with(&[], &["dist"]),
        ..Default::default()
    };
    let mount =
        WorkspaceExclusionMount::default_mount(&root, "/workspace", WorkspaceAccess::ReadWrite);
    let err = resolve(&declarations(&layers), &[mount], &[], &root).unwrap_err();
    assert!(err.to_string().contains("is a directory"), "{err}");
}

#[test]
fn descendants_of_excluded_directories_collapse() {
    let base = tempfile::tempdir().unwrap();
    let root = checkout(
        base.path(),
        "repo",
        &["a/b", "node_modules"],
        &["node_modules/x"],
    );
    let layers = ConfigLayers {
        global: file_with(&["a/b"], &["node_modules/x"]),
        repo: file_with(&["a", "node_modules"], &[]),
        ..Default::default()
    };
    let mount =
        WorkspaceExclusionMount::default_mount(&root, "/workspace", WorkspaceAccess::ReadOnly);
    let resolution = resolve(&declarations(&layers), &[mount], &[], &root).unwrap();
    let plan = &resolution.plans()[0];
    assert_eq!(rels(plan), ["a", "node_modules"]);
    assert_eq!(plan.access(), WorkspaceAccess::ReadOnly);
}

#[test]
fn covering_directories_do_not_hide_invalid_descendant_declarations() {
    let base = tempfile::tempdir().unwrap();
    let root = checkout(base.path(), "repo", &["a/b"], &["a/file"]);
    for global in [false, true] {
        for child in [file_with(&["a/file"], &[]), file_with(&[], &["a/b"])] {
            let layers = if global {
                ConfigLayers {
                    global: child,
                    repo: file_with(&["a"], &[]),
                    ..Default::default()
                }
            } else {
                ConfigLayers {
                    repo: file_with(&["a"], &[]),
                    task: Some(child),
                    ..Default::default()
                }
            };
            let mount = WorkspaceExclusionMount::default_mount(
                &root,
                "/workspace",
                WorkspaceAccess::ReadWrite,
            );
            let override_parent = sourced(&root.join("a"), "/workspace/a", OverlaySource::Cli);
            let err =
                resolve(&declarations(&layers), &[mount], &[override_parent], &root).unwrap_err();
            assert!(err.to_string().contains("not a"), "{err}");
        }
    }
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(root.join("a/b"), root.join("a/link")).unwrap();
        let layers = ConfigLayers {
            repo: file_with(&["a", "a/link"], &[]),
            ..Default::default()
        };
        let mount =
            WorkspaceExclusionMount::default_mount(&root, "/workspace", WorkspaceAccess::ReadWrite);
        let err = resolve(&declarations(&layers), &[mount], &[], &root).unwrap_err();
        assert!(err.to_string().contains("symbolic link"), "{err}");
    }
}

#[cfg(unix)]
#[test]
fn replacing_the_mount_root_with_a_link_to_the_same_object_is_refused() {
    let base = tempfile::tempdir().unwrap();
    let root = checkout(base.path(), "repo", &["node_modules"], &[]);
    let layers = ConfigLayers {
        repo: file_with(&["node_modules"], &[]),
        ..Default::default()
    };
    let mount =
        WorkspaceExclusionMount::default_mount(&root, "/workspace", WorkspaceAccess::ReadWrite);
    let resolution = resolve(&declarations(&layers), &[mount], &[], &root).unwrap();
    let moved = base.path().join("moved");
    std::fs::rename(&root, &moved).unwrap();
    std::os::unix::fs::symlink(&moved, &root).unwrap();
    assert!(resolution.plans()[0].verify_sources().is_err());
    assert!(HostExclusionProbe.root(&root).is_err());
}

#[test]
fn ambiguous_aliases_and_links_are_refused() {
    let base = tempfile::tempdir().unwrap();
    let root = checkout(base.path(), "repo", &[], &["a"]);
    std::fs::hard_link(root.join("a"), root.join("b")).unwrap();
    let layers = ConfigLayers {
        repo: file_with(&[], &["a", "b"]),
        ..Default::default()
    };
    let mount =
        WorkspaceExclusionMount::default_mount(&root, "/workspace", WorkspaceAccess::ReadWrite);
    let err = resolve(
        &declarations(&layers),
        std::slice::from_ref(&mount),
        &[],
        &root,
    )
    .unwrap_err();
    assert!(err.to_string().contains("same host object"), "{err}");

    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(base.path(), root.join("node_modules")).unwrap();
        // Even a global entry is refused through a link: not a verified miss.
        let layers = ConfigLayers {
            global: file_with(&["node_modules"], &[]),
            ..Default::default()
        };
        let err = resolve(&declarations(&layers), &[mount], &[], &root).unwrap_err();
        assert!(err.to_string().contains("symbolic link"), "{err}");
    }
}

#[test]
fn verify_sources_detects_a_created_missing_target_and_a_replaced_component() {
    let base = tempfile::tempdir().unwrap();
    let root = checkout(base.path(), "repo", &["app/node_modules"], &[]);
    let layers = ConfigLayers {
        repo: file_with(&["app/node_modules", "dist"], &[]),
        ..Default::default()
    };
    let mount =
        WorkspaceExclusionMount::default_mount(&root, "/workspace", WorkspaceAccess::ReadWrite);
    let resolution = resolve(&declarations(&layers), &[mount], &[], &root).unwrap();
    let plan = resolution.plans()[0].clone();
    plan.verify_sources().unwrap();
    let identity = workspace_exclusion_identity(resolution.plans()).unwrap();
    std::fs::create_dir(root.join("dist")).unwrap();
    let err = plan.verify_sources().unwrap_err();
    assert!(err.to_string().contains("now exists"), "{err}");
    std::fs::remove_dir(root.join("dist")).unwrap();
    std::fs::rename(root.join("app"), root.join("app-old")).unwrap();
    std::fs::create_dir_all(root.join("app/node_modules")).unwrap();
    assert!(plan.verify_sources().is_err());
    // A changed plan has a different identity.
    let layers = ConfigLayers {
        repo: file_with(&["app/node_modules", "dist"], &[]),
        ..Default::default()
    };
    let again = resolve(
        &declarations(&layers),
        &[WorkspaceExclusionMount::default_mount(
            &root,
            "/workspace",
            WorkspaceAccess::ReadWrite,
        )],
        &[],
        &root,
    )
    .unwrap();
    assert_ne!(
        workspace_exclusion_identity(again.plans()).unwrap(),
        identity
    );
}

#[test]
fn launch_view_accepts_only_plans_for_its_exact_mounts() {
    use crate::data::project::{test_plan, ProjectLaunchView};
    let base = tempfile::tempdir().unwrap();
    let plan = test_plan(base.path(), None, None);
    std::fs::create_dir_all(plan.repos()[1].host_path.join("node_modules")).unwrap();
    let (step, _) = plan
        .step_view(
            Some("web"),
            Some(&["web".to_string()]),
            WorkspaceAccess::ReadOnly,
        )
        .unwrap();
    let step = std::sync::Arc::new(step);
    let cwd = step.repos()[0].guest_path.clone();
    let view =
        ProjectLaunchView::new(step.clone(), "claude", &cwd, WorkspaceAccess::ReadOnly).unwrap();
    assert!(view.workspace_exclusions().is_empty());
    let mounts = view.exclusion_mounts();
    assert_eq!(mounts.len(), 1);
    let layers = ConfigLayers {
        global: file_with(&["node_modules"], &[]),
        ..Default::default()
    };
    let resolution = resolve(&declarations(&layers), &mounts, &[], base.path()).unwrap();
    let plans = resolution.into_plans();
    assert_eq!(plans[0].access(), WorkspaceAccess::ReadOnly);
    let attached = view
        .clone()
        .with_workspace_exclusions(plans.clone())
        .unwrap();
    assert_eq!(attached.workspace_exclusions(), plans.as_slice());
    attached.verify_sources().unwrap();
    // The invocation plan is untouched.
    assert_eq!(plan.repos().len(), 2);

    // A plan resolved for the writable invocation plan does not fit the view.
    let full = resolve(
        &declarations(&layers),
        &plan.exclusion_mounts(),
        &[],
        base.path(),
    )
    .unwrap()
    .into_plans();
    let err = view.clone().with_workspace_exclusions(full).unwrap_err();
    assert!(matches!(
        err,
        crate::data::project::ProjectWorkspaceError::WorkspaceExclusionMismatch { .. }
    ));
    let twice = vec![plans[0].clone(), plans[0].clone()];
    assert!(view.with_workspace_exclusions(twice).is_err());
}
