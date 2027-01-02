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
    let mut s = crate::support::sandbox(
        "engine::project::mounts::docker_and_apple_background_translate_every_project_mount_and_cwd",
    );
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
        awman_test_support::fakes::docker_network(&fake);
        fake.on(&["run"]).stdout("awman-project-fixture\n");
        fake.on(&["stop"]);
        fake.on(&["rm"]);
        let runtime = if program == "docker" {
            ContainerRuntime::docker_in(crate::support::env_snapshot(&s))
        } else {
            ContainerRuntime::apple_in(crate::support::env_snapshot(&s))
        };
        let request = BackgroundLaunchRequest {
            host_access: false,
            private_git: None,
            labels: &[],
            secret_env: &[],
            name: Some("awman-project-fixture"),
            image: "fixture",
            workdir: v.cwd(),
            env: &env,
            literal_env: &Default::default(),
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
    let s = crate::support::sandbox(
        "engine::project::mounts::final_union_rejects_hidden_mounts_writable_aliases_and_changed_cwd",
    );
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
        host_access: false,
        private_git: None,
        image: "fixture",
        workdir: Path::new("/workspace"),
        overlays: &[],
        env: &env_vars,
        literal_env: &Default::default(),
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

/// A user's named-project teardown failed with "conflicting container
/// options: env(GIT_CONFIG_GLOBAL) refused": awman's own grant settings were
/// passed by name, as if they were `env()` values. They are container
/// literals; only the token is name-passed, and the runtime CLI's own
/// environment never sees `GIT_CONFIG_*`.
#[cfg(unix)]
#[test]
fn teardown_publication_grants_reach_phase_containers_as_literals() {
    use awman::data::{
        fs::auth_paths::AuthPathResolver,
        secret::SecretString,
        workflow_prerequisites::{GitRemoteUrl, PrerequisiteStepKind},
        workflow_state::PhaseKind,
    };
    use awman::engine::{
        git::GitEngine,
        overlay::{prerequisite_grants::GrantTarget, OverlayEngine},
        workflow::prerequisite_grants::{
            GitIdentityGrant, IdentitySource, PrerequisiteGrants, TokenGrant, TokenGrantSource,
        },
    };
    let mut s = crate::support::sandbox(
        "engine::project::mounts::teardown_publication_grants_reach_phase_containers_as_literals",
    );
    s.require::<awman_test_support::capability::LocalGit>();
    s.env_mut()
        .set("AWMAN_TEST_DOCKER", "1")
        .set("AWMAN_TEST_APPLE_CONTAINER", "1");
    let token = "test-secret-teardown-grant";
    s.redact(token);
    let v = view(&s, true);
    let primary = v.plan().primary().host_path.clone();
    let source = GitEngine::with_env(crate::support::env_snapshot(&s))
        .capture_workflow_git_source(&primary)
        .unwrap();
    let remote = GitRemoteUrl::parse("https://git.example/team/api.git");
    let grants = PrerequisiteGrants {
        token: Some(TokenGrant {
            secret: SecretString::new(token),
            source: TokenGrantSource::Pasted,
            host: "git.example".into(),
            acquire: None,
        }),
        token_destinations: [remote.redacted.clone()].into_iter().collect(),
        run_identity: Some(GitIdentityGrant {
            name: "Run".into(),
            email: "run@example.test".into(),
            source: IdentitySource::Flag,
        }),
        ..Default::default()
    };
    let fakes: Vec<_> = ["docker", "container"]
        .into_iter()
        .map(|program| {
            let fake = s.install_fake(crate::support::fake_cli_exe(), program);
            awman_test_support::fakes::docker_network(&fake);
            fake.on(&["run"]).stdout("awman-grant-fixture\n");
            fake.on(&["stop"]);
            fake.on(&["rm"]);
            (program, fake)
        })
        .collect();
    for kind in [
        PrerequisiteStepKind::PushBranch,
        PrerequisiteStepKind::CreatePullRequest,
    ] {
        let grant = OverlayEngine::with_auth_resolver(AuthPathResolver::at_home(s.home()))
            .prerequisite_grant_overlays(
                &GrantTarget {
                    repo: Some(&primary),
                    git_source: Some(&source),
                    step_kind: kind,
                    phase: PhaseKind::Teardown,
                    container_home: Some("/root"),
                    remote: Some(&remote),
                    session_git_socket: None,
                },
                &grants,
            )
            .unwrap();
        // What the workflow command hands the phase container factory.
        let env: HashMap<String, String> = grant.identity_env.iter().cloned().collect();
        let literal_env: HashMap<String, String> = grant.env_literals.iter().cloned().collect();
        assert_eq!(literal_env["GIT_CONFIG_GLOBAL"], "/dev/null", "{kind:?}");
        let git_dir = literal_env["GIT_DIR"].clone();
        let private_host = grant
            .transport
            .as_ref()
            .unwrap()
            .metadata_dir()
            .to_path_buf();
        let secret_name = grant.secret_env[0].0.clone();
        let project = ProjectPhaseSpec {
            view: &v,
            image: "fixture",
            overlays: &grant.overlays,
            env: &env,
            builtin_launch: None,
        };

        // Foreground step: a workflow file's own `env` cannot replace them.
        let step_env = HashMap::from([
            (
                "GIT_CONFIG_GLOBAL".to_string(),
                "/workflow/override".to_string(),
            ),
            ("STEP".to_string(), "kept".to_string()),
        ]);
        let resolved = PhaseStepContainerSpec {
            host_access: false,
            private_git: grant.transport.as_ref(),
            image: "fixture",
            workdir: v.cwd(),
            overlays: &grant.overlays,
            env: &env,
            literal_env: &literal_env,
            command: "true",
            step_env: Some(&step_env),
            builtin_launch: None,
        }
        .project_options(&project)
        .unwrap_or_else(|e| panic!("{kind:?}: {e}"));
        // Merely spelling the helper's directory (or its guest path) is not
        // authority. Only the exact owned bind can cross the final boundary.
        let mut untyped = resolved.clone();
        untyped.private_git.clear();
        assert!(untyped.validate_project_workspace(&v).is_err());
        let mut alias = resolved.clone();
        alias.overlays.push(OverlaySpec {
            host_path: private_host.clone(),
            container_path: PathBuf::from("/forged-publication"),
            permission: OverlayPermission::ReadWrite,
        });
        assert!(alias.validate_project_workspace(&v).is_err());
        let mut duplicate = resolved.clone();
        duplicate.overlays.push(
            duplicate
                .overlays
                .iter()
                .find(|mount| mount.host_path == private_host)
                .unwrap()
                .clone(),
        );
        assert!(duplicate.validate_project_workspace(&v).is_err());
        let literal = |key: &str| -> Vec<&str> {
            resolved
                .env_literal
                .iter()
                .filter(|l| l.key == key)
                .map(|l| l.value.as_str())
                .collect()
        };
        assert_eq!(literal("GIT_CONFIG_GLOBAL"), ["/dev/null"]);
        assert_eq!(literal("GIT_DIR"), [git_dir.as_str()]);
        assert_eq!(literal("STEP"), ["kept"]);
        assert!(resolved.env_overrides.iter().all(|(key, _)| {
            key.starts_with("GIT_AUTHOR_") || key.starts_with("GIT_COMMITTER_")
        }));

        for (program, fake) in &fakes {
            let program = *program;
            let runtime = if program == "docker" {
                ContainerRuntime::docker_in(crate::support::env_snapshot(&s))
            } else {
                ContainerRuntime::apple_in(crate::support::env_snapshot(&s))
            };
            let request = BackgroundLaunchRequest {
                host_access: false,
                private_git: grant.transport.as_ref(),
                labels: &[],
                secret_env: &grant.secret_env,
                name: Some("awman-grant-fixture"),
                image: "fixture",
                workdir: v.cwd(),
                env: &env,
                literal_env: &literal_env,
                overlays: &grant.overlays,
                builtin_launch: None,
            };
            runtime
                .launch_background(&BackgroundLaunchRequest {
                    workdir: &primary,
                    ..request
                })
                .unwrap()
                .kill()
                .unwrap();
            // The named-project background container (the failing path) and
            // the single-repository one.
            runtime
                .start_project_background(&request, &project)
                .unwrap_or_else(|e| panic!("{kind:?} {program}: {e}"))
                .kill()
                .unwrap();
            runtime
                .launch_background(&BackgroundLaunchRequest {
                    workdir: &s.work(),
                    ..request
                })
                .unwrap()
                .kill()
                .unwrap();
            let calls = fake.calls();
            let runs: Vec<_> = calls
                .iter()
                .filter(|c| c.argv.first().is_some_and(|a| a == "run"))
                .collect();
            // The writable Git checkout, named project and plain directory.
            assert!(runs.len() >= 3, "{program}");
            let git_dir_literal = format!("GIT_DIR={git_dir}");
            for run in &runs[runs.len() - 3..] {
                let argv = &run.argv;
                let passes = |value: &str| argv.windows(2).any(|a| a[0] == "-e" && a[1] == value);
                assert!(passes("GIT_CONFIG_GLOBAL=/dev/null"), "{program}: {argv:?}");
                assert!(passes(&git_dir_literal), "{program}: {argv:?}");
                assert!(passes(&secret_name), "{program}: token by name: {argv:?}");
                assert!(!argv.iter().any(|a| a.contains(token)), "{program}");
                assert_eq!(run.env.get(&secret_name).map(String::as_str), Some(token));
                // The runtime CLI keeps the launcher's own Git settings.
                let launcher = crate::support::env_snapshot(&s);
                for key in literal_env.keys() {
                    assert_eq!(
                        run.env.get(key).map(String::as_str),
                        launcher.get(key),
                        "{program}: {key} must not configure the runtime CLI"
                    );
                }
            }

            // The deny-list still refuses the same names passed by name.
            let mut by_name = env.clone();
            by_name.extend(literal_env.clone());
            let refused = runtime
                .start_project_background(
                    &BackgroundLaunchRequest {
                        env: &by_name,
                        literal_env: &HashMap::new(),
                        ..request
                    },
                    &ProjectPhaseSpec {
                        env: &by_name,
                        ..project
                    },
                )
                .err()
                .expect("name-passed GIT_CONFIG_* must stay refused")
                .to_string();
            assert!(refused.contains("refused"), "{refused}");
        }
        // A helper cannot re-authorize a replacement at its old pathname.
        let saved = private_host.with_extension("held");
        std::fs::rename(&private_host, &saved).unwrap();
        std::fs::create_dir(&private_host).unwrap();
        assert!(resolved.validate_project_workspace(&v).is_err());
        assert!(grant.transport.as_ref().unwrap().container_mount().is_err());
        std::fs::remove_dir(&private_host).unwrap();
        std::os::unix::fs::symlink(&saved, &private_host).unwrap();
        assert!(resolved.validate_project_workspace(&v).is_err());
        std::fs::remove_file(&private_host).unwrap();
        std::fs::rename(&saved, &private_host).unwrap();
        resolved.validate_project_workspace(&v).unwrap();
    }
}

#[test]
fn private_publication_mount_retains_its_owner_until_options_are_dropped() {
    let s = crate::support::sandbox(
        "engine::project::mounts::private_publication_mount_retains_its_owner_until_options_are_dropped",
    );
    let repo = RepoBuilder::new(&s, "publication-owner")
        .file("README", "fixture")
        .init();
    let git = awman::engine::git::GitEngine::with_env(crate::support::env_snapshot(&s));
    let source = git.capture_workflow_git_source(repo.path()).unwrap();
    let owner = Arc::new(
        git.isolate_workflow_transport(&source, "https://example.invalid/o/r")
            .unwrap(),
    );
    let path = owner.metadata_dir().to_path_buf();
    let owned = owner.container_mount().unwrap();
    let mut options = ResolvedContainerOptions::resolve([
        ContainerOption::Overlay(OverlaySpec {
            host_path: path.clone(),
            container_path: awman::engine::git::remote_push::CONTAINER_WORKFLOW_GIT_DIR.into(),
            permission: OverlayPermission::ReadWrite,
        }),
        ContainerOption::PrivateGit(owned),
    ])
    .unwrap();
    drop(owner);
    assert!(path.is_dir());
    // The builtin execution retains mount guards after consuming the bag.
    let execution_guards = std::mem::take(&mut options.prompt_files);
    drop(options);
    assert!(path.is_dir());
    drop(execution_guards);
    assert!(!path.exists());
}
