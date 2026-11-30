use awman::{
    data::{mount_authority::MountAuthority, project::*, workspace::WorkspaceAccess},
    engine::container::{
        background::BackgroundLaunchRequest,
        options::{
            project_workspace_options, ContainerOption, OverlayPermission, OverlaySpec,
            ResolvedContainerOptions,
        },
        phase_step::{PhaseStepContainerSpec, ProjectPhaseSpec},
        ContainerRuntime,
    },
};
use awman_test_support::{fixtures::RepoBuilder, TestSandbox};
use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    sync::Arc,
};
fn view(s: &TestSandbox, readonly: bool) -> ProjectLaunchView {
    let a = RepoBuilder::new(s, "api checkout 'quoted'")
        .file("README.md", "a")
        .init();
    let b = RepoBuilder::new(s, "web").file("README.md", "b").init();
    let bindings: Vec<_> = [("api", a.path()), ("web", b.path())]
        .into_iter()
        .map(|(slug, root)| PinnedBinding {
            id: RepoBindingId::new(),
            slug: RepoSlug::parse(slug).unwrap(),
            mount_scope: BindingMountScope::GitRoot,
            host_root: root.canonicalize().unwrap(),
            authority: MountAuthority::exact_workdir(root).unwrap(),
            is_git: true,
        })
        .collect();
    let id = ProjectId::new();
    let name = ProjectName::parse("Payments").unwrap();
    let dir = ProjectDirName::derive(&name, id, &[]);
    let env = crate::support::env_snapshot(s);
    let root = awman::data::fs::data_paths::config_home(&env)
        .unwrap()
        .join("projects")
        .join(dir.as_str());
    std::fs::create_dir_all(&root).unwrap();
    let pin = ProjectPin {
        project_id: id,
        name,
        dir_name: dir.clone(),
        config_revision: ProjectRevision::of_bytes(b"{}"),
        metadata_digest: "fixture".into(),
        setup_source: SetupSource::Project,
        setup_root: SetupRoot::Project {
            root,
            project_id: id,
            dir_name: dir,
        },
        primary: bindings[0].id,
        bindings,
        subdir: None,
    };
    let access = WorkspaceAccess::from_read_only(readonly);
    let p = Arc::new(
        ResolvedProjectWorkspace::build(ProjectWorkspaceInput {
            pin: &pin,
            access,
            project_dockerfile_override: None,
            agent: Some("codex"),
            other_guest_paths: &[],
        })
        .unwrap(),
    );
    ProjectLaunchView::new(p, "codex", Path::new("/workspace/repos/api"), access).unwrap()
}
#[test]
fn docker_and_apple_background_translate_every_project_mount_and_cwd() {
    let mut s=crate::support::sandbox("engine::project::mounts::docker_and_apple_background_translate_every_project_mount_and_cwd");
    s.env_mut()
        .set("AWMAN_TEST_DOCKER", "1")
        .set("AWMAN_TEST_APPLE_CONTAINER", "1");
    let v = view(&s, true);
    let env = HashMap::new();
    let overlays = [];
    let project = ProjectPhaseSpec {
        view: &v,
        image: "fixture",
        overlays: &overlays,
        env: &env,
        builtin_launch: None,
    };
    for program in ["docker", "container"] {
        let fake = s.install_fake(crate::support::fake_cli_exe(), program);
        fake.on(&["run"]).stdout("awman-project-fixture\n");
        fake.on(&["stop"]);
        fake.on(&["rm"]);
        let runtime = if program == "docker" {
            ContainerRuntime::docker_in(crate::support::env_snapshot(&s))
        } else {
            ContainerRuntime::apple_in(crate::support::env_snapshot(&s))
        };
        let request = BackgroundLaunchRequest {
            labels: &[],
            secret_env: &[],
            name: Some("awman-project-fixture"),
            image: "fixture",
            workdir: v.cwd(),
            env: &env,
            overlays: &[],
            builtin_launch: None,
        };
        runtime
            .start_project_background(&request, &project)
            .unwrap()
            .kill()
            .unwrap();
        let calls = fake.calls();
        let argv = &calls
            .iter()
            .find(|c| c.argv.first().is_some_and(|a| a == "run"))
            .unwrap()
            .argv;
        assert!(argv.windows(2).any(|a| a == ["-w", "/workspace/repos/api"]));
        for mount in awman::engine::container::options::project_mounts(v.plan()) {
            let expected = format!(
                "{}:{}:ro",
                mount.host_path.display(),
                mount.container_path.display()
            );
            assert!(
                argv.windows(2).any(|a| a[0] == "-v" && a[1] == expected),
                "{argv:?}"
            );
        }
        assert!(!argv
            .iter()
            .any(|a| a.starts_with(&format!("{}:", s.work().display()))));
        assert!(argv.iter().any(|a| a == "-d"));
        let project_label = format!("awman.project={}", v.plan().project_id());
        assert!(argv.iter().any(|a| a == &project_label));
    }
}
#[test]
fn final_union_rejects_hidden_mounts_writable_aliases_and_changed_cwd() {
    let s=crate::support::sandbox("engine::project::mounts::final_union_rejects_hidden_mounts_writable_aliases_and_changed_cwd");
    let v = view(&s, true);
    let env = crate::support::env_snapshot(&s);
    for overlay in [
        OverlaySpec {
            host_path: v.plan().primary().host_path.clone(),
            container_path: "/workspace/repos/api/src".into(),
            permission: OverlayPermission::ReadOnly,
        },
        OverlaySpec {
            host_path: v.plan().primary().host_path.clone(),
            container_path: "/alias".into(),
            permission: OverlayPermission::ReadWrite,
        },
        OverlaySpec {
            host_path: s.work().to_path_buf(),
            container_path: "/workspace".into(),
            permission: OverlayPermission::ReadOnly,
        },
    ] {
        let mut opts = project_workspace_options(&v);
        opts.push(ContainerOption::Overlay(overlay));
        assert!(ResolvedContainerOptions::resolve_in(opts, &env).is_err());
    }
    let mut opts = project_workspace_options(&v);
    opts.push(ContainerOption::WorkingDir(PathBuf::from(
        "/workspace/repos/web",
    )));
    assert!(ResolvedContainerOptions::resolve_in(opts, &env).is_err());
    let env_vars = HashMap::new();
    let spec = PhaseStepContainerSpec {
        image: "fixture",
        workdir: Path::new("/workspace"),
        overlays: &[],
        env: &env_vars,
        command: "true",
        step_env: None,
        builtin_launch: None,
    };
    assert!(spec
        .project_options(&ProjectPhaseSpec {
            view: &v,
            image: "fixture",
            overlays: &[],
            env: &env_vars,
            builtin_launch: None
        })
        .is_err());
}
