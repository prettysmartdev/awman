//! Production command admission and option construction for the protected view.
use super::*;
use awman::data::git_layout::{CheckoutKind, GitMountRole};
use awman::engine::container::options::{ContainerOption, OverlaySpec, ResolvedContainerOptions};

#[tokio::test(flavor = "multi_thread")]
async fn chat_prompt_and_workflow_share_the_protected_main_plan() {
    let s = support::sandbox("command::read_only_workspace::protected_git::chat_prompt_and_workflow_share_the_protected_main_plan");
    let f = fixture(&s, "routes", ONE_STEP, true);
    let (_, chat) = run_chat(&f, WorkspaceAccess::ReadWrite, false).await;
    let (_, prompt) = run_prompt(&f, WorkspaceAccess::ReadWrite, false, None).await;
    let (_, workflow) = run_workflow(&f, WorkspaceAccess::ReadWrite, false, false).await;
    let launches = f.launches();
    assert_eq!(launches.len(), 3, "{chat}\n{prompt}\n{workflow}");
    for launch in launches {
        assert_eq!(launch.git.len(), 1);
        let plan = &launch.git[0];
        assert_eq!(plan.layout().kind(), CheckoutKind::Main);
        assert_eq!(
            launch.git_identity,
            awman::data::git_layout::git_protection_identity(&launch.git)
        );
        assert_eq!(
            launch.permission("/workspace/.git"),
            Some(OverlayPermission::ReadWrite)
        );
        assert_eq!(
            launch.permission("/workspace/.git/worktrees"),
            Some(OverlayPermission::ReadOnly)
        );
        assert!(plan
            .mounts()
            .iter()
            .any(|m| m.role() == GitMountRole::Registry));
    }
    s.finish();
}

#[tokio::test(flavor = "multi_thread")]
async fn linked_prompt_uses_verified_own_admin_and_read_only_common_root() {
    let s = support::sandbox("command::read_only_workspace::protected_git::linked_prompt_uses_verified_own_admin_and_read_only_common_root");
    let mut f = fixture(&s, "linked-routes", ONE_STEP, true);
    let linked = s.work().join("selected");
    f.engines
        .git_engine
        .create_worktree(f.session.git_root(), &linked, "selected")
        .unwrap();
    f.session =
        Session::open_worktree_with_invoker_config(linked.clone(), linked, &f.session).unwrap();
    // A session worktree is independent of the lease confinement policy.
    f.engines.agent_engine = Arc::new(AgentEngine::new(
        f.engines.overlay_engine.clone(),
        f.runtime.clone(),
    ));
    let (_, events) = run_prompt(&f, WorkspaceAccess::ReadWrite, false, None).await;
    let launches = f.launches();
    assert_eq!(launches.len(), 1, "{events}");
    if !cfg!(unix) {
        assert!(launches[0].git.is_empty());
        let (_, events) = run_prompt(&f, WorkspaceAccess::ReadOnly, false, None).await;
        let launches = f.launches();
        assert_eq!(launches.len(), 2, "{events}");
        assert!(launches[1].git.is_empty());
        s.finish();
        return;
    }
    let plan = &launches[0].git[0];
    assert_eq!(plan.layout().kind(), CheckoutKind::Linked);
    assert_eq!(
        launches[0].permission(&plan.layout().common_dir().display().to_string()),
        Some(OverlayPermission::ReadOnly)
    );
    for role in [
        GitMountRole::CheckoutPointer,
        GitMountRole::BacklinkTarget,
        GitMountRole::OwnGitdirLink,
        GitMountRole::OwnCommondirLink,
    ] {
        assert!(plan
            .mounts()
            .iter()
            .any(|m| m.role() == role && m.permission() == OverlayPermission::ReadOnly));
    }
    let root = f.session.git_root().to_path_buf();
    f.session = Session::open_at_git_root(
        root.clone(),
        root,
        SessionOpenOptions {
            env: Some(support::env_snapshot(&s)),
            ..Default::default()
        },
    )
    .unwrap();
    let (_, events) = run_prompt(&f, WorkspaceAccess::ReadOnly, false, None).await;
    let launches = f.launches();
    assert_eq!(launches.len(), 2, "{events}");
    assert_eq!(launches[1].git[0].layout().kind(), CheckoutKind::Linked);
    assert!(launches[1].git[0]
        .mounts()
        .iter()
        .all(|m| m.permission() == OverlayPermission::ReadOnly));
    s.finish();
}

#[tokio::test(flavor = "multi_thread")]
async fn unsupported_layout_and_overlay_alias_are_refused_before_build() {
    let s = support::sandbox("command::read_only_workspace::protected_git::unsupported_layout_and_overlay_alias_are_refused_before_build");
    let mut f = fixture(&s, "aliases", ONE_STEP, true);
    f.engines.agent_engine = Arc::new(AgentEngine::new(
        f.engines.overlay_engine.clone(),
        f.runtime.clone(),
    ));
    let mut flags = prompt_flags(false);
    flags.session.overlay = vec![format!(
        "dir({}:/alias)",
        f.session.git_root().join(".git").display()
    )];
    let bus = EventBus::new(128);
    let result = ExecPromptCommand::new(flags, f.engines.clone(), f.session.clone())
        .run_with_frontend(Box::new(ApiDispatchFrontend::new(
            "exec prompt",
            &[],
            bus.sender(),
        )))
        .await;
    assert!(result
        .unwrap_err()
        .to_string()
        .contains("protected Git metadata"));
    assert_eq!(f.builds(), 0);
    #[cfg(unix)]
    {
        let registry = f.session.git_root().join(".git/worktrees");
        if registry.exists() {
            std::fs::remove_dir(&registry).unwrap();
        }
        let other = s.work().join("other-registry");
        std::fs::create_dir(&other).unwrap();
        std::os::unix::fs::symlink(other, registry).unwrap();
        let (result, _) = run_prompt(&f, WorkspaceAccess::ReadWrite, false, None).await;
        assert!(result
            .unwrap_err()
            .to_string()
            .contains("unsupported Git layout"));
        assert_eq!(f.builds(), 0);
    }
    s.finish();
}

#[test]
fn phase_shell_and_reuse_use_the_same_plan_and_reject_old_identity() {
    let s = support::sandbox("command::read_only_workspace::protected_git::phase_shell_and_reuse_use_the_same_plan_and_reject_old_identity");
    let f = fixture(&s, "phase", ONE_STEP, true);
    let env = Default::default();
    let spec = awman::engine::container::PhaseStepContainerSpec {
        private_git: None,
        builtin_launch: None,
        image: "fixture",
        workdir: f.session.git_root(),
        overlays: &[],
        env: &env,
        literal_env: &env,
        command: "true",
        step_env: None,
    };
    let resolved = ResolvedContainerOptions::resolve_in(
        spec.protected_options(f.session.env()).unwrap(),
        f.session.env(),
    )
    .unwrap();
    awman::engine::container::ContainerRuntime::docker()
        .build(resolved.clone())
        .unwrap();
    let mut apple_grant = resolved.clone();
    apple_grant.allow_docker = true;
    let refused = awman::engine::container::ContainerRuntime::apple()
        .build(apple_grant)
        .err()
        .unwrap();
    assert!(refused.to_string().contains("docker()"));
    assert_eq!(resolved.protected_git.len(), 1);
    let sandbox = awman::engine::sandbox::options::ResolvedSandboxOptions {
        workspace_dir: f.session.git_root().into(),
        host_env: Some(f.session.env().clone()),
        ..Default::default()
    };
    assert!(matches!(
        sandbox.validate_git_view(),
        Err(EngineError::ProtectedGitViewUnsupported { .. })
    ));
    // The final sandbox boundary must also reject metadata itself as a
    // workspace: it has no nested `.git` entry to trigger checkout checks.
    let metadata_workspace = awman::engine::sandbox::options::ResolvedSandboxOptions {
        workspace_dir: f.session.git_root().join(".git"),
        ..sandbox
    };
    assert!(matches!(
        metadata_workspace.validate_git_view(),
        Err(EngineError::UnsupportedGitLayout { .. })
    ));
    let legacy = ResolvedContainerOptions::resolve_in(
        [ContainerOption::Overlay(OverlaySpec {
            host_path: f.session.git_root().into(),
            container_path: "/workspace".into(),
            permission: OverlayPermission::ReadWrite,
        })],
        f.session.env(),
    )
    .unwrap();
    let refused = awman::engine::container::ContainerRuntime::docker()
        .build(legacy)
        .err()
        .unwrap();
    assert!(refused
        .to_string()
        .contains("requires a protected Git mount plan"));
    let plan = &resolved.protected_git[0];
    let guest = if cfg!(windows) {
        std::path::Path::new("/workspace")
    } else {
        f.session.git_root()
    };
    assert_eq!(plan.workspace_guest(), guest);
    plan.verify_reuse().unwrap();
    // Attach uses /workspace for agents; construct that same production view.
    let opts = f
        .engines
        .agent_engine
        .protected_workspace_options(
            &f.session,
            std::path::Path::new("/workspace"),
            WorkspaceAccess::ReadWrite,
        )
        .unwrap();
    let mut options = opts;
    options.push(ContainerOption::Overlay(OverlaySpec {
        host_path: f.session.git_root().into(),
        container_path: "/workspace".into(),
        permission: OverlayPermission::ReadWrite,
    }));
    let agent = ResolvedContainerOptions::resolve(options).unwrap();
    let mounts: Vec<_> = agent.overlays.iter().map(|o| json!({"Type":"bind", "Source":o.host_path, "Destination":o.container_path, "RW":o.permission == OverlayPermission::ReadWrite})).collect();
    let mut inspect = json!({"Mounts": mounts, "Config":{"Labels":{"awman.git-protection":agent.git_protection_identity()}}});
    awman::engine::container::validate_attach_git_protection(&inspect, "fixture", f.session.env())
        .unwrap();
    let mut writable_registry = inspect.clone();
    let registry = writable_registry["Mounts"]
        .as_array_mut()
        .unwrap()
        .iter_mut()
        .find(|m| m["Destination"] == "/workspace/.git/worktrees")
        .unwrap();
    registry["RW"] = json!(true);
    awman::engine::container::validate_attach_git_protection(
        &writable_registry,
        "fixture",
        f.session.env(),
    )
    .unwrap_err();
    inspect["Config"]["Labels"] = json!({});
    let error = awman::engine::container::validate_attach_git_protection(
        &inspect,
        "fixture",
        f.session.env(),
    )
    .unwrap_err();
    assert!(error.to_string().contains("stop and recreate"));
    assert!(f.session.git_root().is_dir());
    s.finish();
}

#[tokio::test(flavor = "multi_thread")]
async fn docker_grant_warns_through_api_and_workflow_requests_do_not_grant() {
    let s = support::sandbox("command::read_only_workspace::protected_git::docker_grant_warns_through_api_and_workflow_requests_do_not_grant");
    let mut f = fixture(&s, "docker-grant", ONE_STEP, true);
    f.engines.agent_engine = Arc::new(AgentEngine::new(
        f.engines.overlay_engine.clone(),
        f.runtime.clone(),
    ));
    let (_, events) = run_prompt(&f, WorkspaceAccess::ReadWrite, true, None).await;
    assert_eq!(f.builds(), 1, "{events}");
    assert!(events.contains("host Docker daemon"), "{events}");
    assert!(
        events.contains("Worktree mount protection does not cover this access"),
        "{events}"
    );
    let request = "overlays = ['docker()']\n\n[[step]]\nname = 'run'\nprompt = 'look around'\n";
    let mut f = fixture(&s, "docker-request", request, true);
    f.engines.agent_engine = Arc::new(AgentEngine::new(
        f.engines.overlay_engine.clone(),
        f.runtime.clone(),
    ));
    let (_, events) = run_workflow(&f, WorkspaceAccess::ReadWrite, false, false).await;
    assert_eq!(f.builds(), 1, "{events}");
    assert!(
        events.contains("does not grant host Docker access"),
        "{events}"
    );
    assert!(
        !events.contains("Worktree mount protection does not cover this access"),
        "{events}"
    );
    s.finish();
}

#[tokio::test(flavor = "multi_thread")]
async fn stored_squad_docker_declaration_is_never_a_cli_grant() {
    use awman::data::config::overlays::{OverlaySource, TypedOverlay};
    let s = support::sandbox("command::read_only_workspace::protected_git::stored_squad_docker_declaration_is_never_a_cli_grant");
    let mut f = fixture(&s, "squad-source", ONE_STEP, true);
    f.engines.agent_engine = Arc::new(AgentEngine::new(
        f.engines.overlay_engine.clone(),
        f.runtime.clone(),
    ));
    for source in [
        OverlaySource::SquadTask,
        OverlaySource::Lease,
        OverlaySource::WorkflowEntry,
    ] {
        let collected = f
            .session
            .effective_config()
            .collected_overlays_from(vec![TypedOverlay::Docker], source, None, None)
            .unwrap();
        assert!(!collected.docker.effective());
        assert_eq!(collected.docker.requested_by, [source]);
    }
    for trusted in [false, true] {
        if trusted {
            ConfigTree::new().global(json!({"overlays":["docker()"], "agents":{"auth":{"refresh":{"enabled":false}}}})).write(&s, Some(f.session.git_root()));
            let root = f.session.git_root().to_path_buf();
            f.session = Session::open_at_git_root(
                root.clone(),
                root,
                SessionOpenOptions {
                    env: Some(support::env_snapshot(&s)),
                    ..Default::default()
                },
            )
            .unwrap();
        }
        let bus = EventBus::new(1024);
        let mut log = bus.subscribe_log();
        let mut flags = workflow_flags(false, false);
        flags.overlay = vec!["docker()".into()];
        flags.overlay_source = OverlaySource::SquadTask;
        let _ = ExecWorkflowCommand::new(flags, f.engines.clone(), f.session.clone())
            .run_with_frontend(Box::new(ApiDispatchFrontend::new(
                "exec workflow",
                &[],
                bus.sender(),
            )))
            .await;
        let events = drain(&mut log);
        let launches = f.launches();
        assert_eq!(launches.len(), if trusted { 2 } else { 1 }, "{events}");
        assert_eq!(launches.last().unwrap().allow_docker, trusted);
        assert!(
            events.contains(if trusted {
                "Worktree mount protection does not cover this access"
            } else {
                "does not grant host Docker access"
            }),
            "{events}"
        );
    }
    let catalogue = CommandCatalogue::get();
    for route in [
        &["exec", "prompt"][..],
        &["remote", "exec", "prompt"],
        &["ready"],
        &["edit", "spec"],
    ] {
        let error = catalogue
            .parse_raw_args(route, &["--allow-docker".into()])
            .unwrap_err();
        assert!(
            error.to_string().contains("--overlay 'docker()'"),
            "{route:?}: {error}"
        );
    }
    s.finish();
}

#[tokio::test(flavor = "multi_thread")]
async fn configured_docker_grants_refuse_read_only_before_build() {
    use awman::data::config::env::{EnvSnapshot, AWMAN_OVERLAYS};
    use std::collections::BTreeMap;
    let s = support::sandbox("command::read_only_workspace::protected_git::configured_docker_grants_refuse_read_only_before_build");
    for source in ["global", "environment", "set"] {
        let mut f = fixture(&s, &format!("docker-{source}"), ONE_STEP, true);
        let root = f.session.git_root().to_path_buf();
        let mut vars: BTreeMap<String, String> = s
            .env()
            .iter()
            .map(|(k, v)| {
                (
                    k.to_string_lossy().into_owned(),
                    v.to_string_lossy().into_owned(),
                )
            })
            .collect();
        if source == "global" {
            ConfigTree::new().global(json!({"overlays":["docker()"], "agents":{"auth":{"refresh":{"enabled":false}}}})).write(&s, Some(&root));
        }
        if source == "environment" {
            vars.insert(AWMAN_OVERLAYS.into(), "docker()".into());
        }
        let overrides = if source == "set" {
            vec![("overlays".into(), json!(["docker()"]))]
        } else {
            Vec::new()
        };
        f.session = Session::open_at_git_root(
            root.clone(),
            root,
            SessionOpenOptions {
                env: Some(EnvSnapshot::from_full_env(vars)),
                overrides: awman::data::config::ConfigOverrides(overrides),
                ..Default::default()
            },
        )
        .unwrap();
        let (result, _) = run_prompt(&f, WorkspaceAccess::ReadOnly, false, None).await;
        assert!(
            matches!(result, Err(CommandError::InvalidFlagValue { .. })),
            "{source}: {result:?}"
        );
        assert_eq!(f.builds(), 0);
    }
    s.finish();
}

#[tokio::test(flavor = "multi_thread")]
async fn omitted_separate_git_directory_cannot_reenter_through_a_parent_overlay() {
    let s = support::sandbox("command::read_only_workspace::protected_git::omitted_separate_git_directory_cannot_reenter_through_a_parent_overlay");
    let mut f = fixture(&s, "separate", ONE_STEP, true);
    let root = f.session.git_root().to_path_buf();
    let store = s.work().join("external-git-store");
    std::fs::create_dir(&store).unwrap();
    let common = store.join("metadata");
    std::fs::rename(root.join(".git"), &common).unwrap();
    std::fs::write(root.join(".git"), format!("gitdir: {}\n", common.display())).unwrap();
    f.session = Session::open_at_git_root(
        root.clone(),
        root,
        SessionOpenOptions {
            env: Some(support::env_snapshot(&s)),
            ..Default::default()
        },
    )
    .unwrap();
    f.engines.agent_engine = Arc::new(AgentEngine::new(
        f.engines.overlay_engine.clone(),
        f.runtime.clone(),
    ));
    let (_, events) = run_prompt(&f, WorkspaceAccess::ReadWrite, false, None).await;
    assert_eq!(
        f.builds(),
        1,
        "the separate Git directory itself stays unmounted: {events}"
    );
    assert!(f.launches()[0].git.is_empty());
    let mut flags = prompt_flags(false);
    flags.session.overlay = vec![format!("dir({}:/external)", store.display())];
    let bus = EventBus::new(128);
    let result = ExecPromptCommand::new(flags, f.engines.clone(), f.session.clone())
        .run_with_frontend(Box::new(ApiDispatchFrontend::new(
            "exec prompt",
            &[],
            bus.sender(),
        )))
        .await;
    let error = result.unwrap_err();
    assert!(
        error.to_string().contains("protected Git metadata"),
        "{error}"
    );
    assert_eq!(f.builds(), 1, "the alias was refused before build");
    s.finish();
}
