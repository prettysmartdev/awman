use awman::{
    command::project::{launch_plan::*, ops::ProjectOperations, session::BindingAuthorizer},
    data::{
        config::env::EnvSnapshot,
        mount_authority::MountAuthority,
        project::*,
        session::{AgentHandle, AgentName, Session, SessionOpenOptions},
        workspace::WorkspaceAccess,
    },
    engine::{
        agent_runtime::{
            AgentInstance, AgentRuntimeEngine, AgentStats, Capabilities, ImageAcquisition,
            ReadyAgentOptions, ResolvedAgentOptions,
        },
        container::BuildRequest,
        error::EngineError,
        git::GitEngine,
    },
};
use awman_test_support::{fixtures::RepoBuilder, TestSandbox};
use std::{
    path::PathBuf,
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    },
};

pub(super) struct Fixture {
    pub env: EnvSnapshot,
    pub pin: ProjectPin,
    pub session: Session,
    pub git: GitEngine,
}
pub(super) fn fixture(s: &TestSandbox, owned: bool, subdir: bool) -> Fixture {
    fixture_with(s, owned, subdir, &[])
}
/// `fixture` with further Git bindings after `api` (primary) and `web`.
pub(super) fn fixture_with(s: &TestSandbox, owned: bool, subdir: bool, extra: &[&str]) -> Fixture {
    fixture_settings(s, owned, subdir, extra, None)
}
/// `fixture_with`, with a project `workItems` settings block.
pub(super) fn fixture_settings(
    s: &TestSandbox,
    owned: bool,
    subdir: bool,
    extra: &[&str],
    work_items: Option<serde_json::Value>,
) -> Fixture {
    let api = RepoBuilder::new(s, "api")
        .file("Dockerfile.dev", "FROM scratch\n")
        .file("src/lib.rs", "// api\n")
        .init();
    let web = RepoBuilder::new(s, "web")
        .file("Dockerfile.dev", "FROM scratch\n")
        .file("package.json", "{}\n")
        .init();
    let extra_repos: Vec<_> = extra
        .iter()
        .map(|slug| {
            RepoBuilder::new(s, slug)
                .file("README.md", "extra\n")
                .init()
        })
        .collect();
    let env = crate::support::env_snapshot(s);
    let git = GitEngine::with_env(env.clone());
    let store = ProjectStore::from_env(&env).unwrap();
    let bindings: Vec<_> = [("api", api.path()), ("web", web.path())]
        .into_iter()
        .chain(
            extra
                .iter()
                .copied()
                .zip(extra_repos.iter().map(|r| r.path())),
        )
        .map(|(slug, path)| RepoBinding {
            id: RepoBindingId::new(),
            slug: RepoSlug::parse(slug).unwrap(),
            source: BindingSource::Local {
                root: path.canonicalize().unwrap(),
            },
            mount_scope: BindingMountScope::GitRoot,
        })
        .collect();
    let setup_source = if owned {
        SetupSource::Project
    } else {
        SetupSource::PrimaryRepo
    };
    let r = store
        .create(NewProject {
            name: ProjectName::parse("Payments <data>").unwrap(),
            primary_repo_id: bindings[0].id,
            repos: bindings.clone(),
            setup_source,
            default_agent: None,
        })
        .unwrap();
    let r = match work_items {
        Some(settings) => store
            .update_settings(r.metadata.id, &r.revision, &mut |doc| {
                doc["workItems"] = settings.clone();
                Ok(())
            })
            .unwrap(),
        None => r,
    };
    if owned {
        std::fs::create_dir_all(r.dir.join(".awman")).unwrap();
        std::fs::write(r.dir.join("Dockerfile.dev"), "FROM scratch\n").unwrap();
        std::fs::write(r.dir.join(".awman/Dockerfile.codex"), "FROM scratch\n").unwrap();
    }
    let r = ProjectOperations::new(&store, &git, &env, BindingAuthorizer::LocalOwner)
        .approve(r.metadata.id, &r.revision)
        .unwrap()
        .record;
    let pin = ProjectPin {
        project_id: r.metadata.id,
        name: r.metadata.name.clone(),
        dir_name: r.dir_name.clone(),
        config_revision: r.revision.clone(),
        metadata_digest: r.metadata.digest(),
        setup_source,
        setup_root: if owned {
            SetupRoot::Project {
                root: r.dir.clone(),
                project_id: r.metadata.id,
                dir_name: r.dir_name.clone(),
            }
        } else {
            SetupRoot::Repo {
                root: api.path().canonicalize().unwrap(),
            }
        },
        bindings: bindings
            .iter()
            .map(|b| {
                let BindingSource::Local { root } = &b.source else {
                    unreachable!()
                };
                PinnedBinding {
                    id: b.id,
                    slug: b.slug.clone(),
                    mount_scope: b.mount_scope,
                    host_root: root.clone(),
                    authority: MountAuthority::exact_workdir(root).unwrap(),
                    is_git: true,
                }
            })
            .collect(),
        primary: bindings[0].id,
        subdir: subdir.then(|| "src".into()),
    };
    let root = pin.primary_binding().host_root.clone();
    let mut session = Session::open_at_git_root(
        root.clone(),
        root,
        SessionOpenOptions {
            env: Some(env.clone()),
            ..Default::default()
        },
    )
    .unwrap();
    session.pin_project(pin.clone(), &r).unwrap();
    Fixture {
        env,
        pin,
        session,
        git,
    }
}
pub(super) fn plan(f: &Fixture, access: WorkspaceAccess) -> Arc<ResolvedProjectWorkspace> {
    let runtime = Runtime::new(true);
    resolve_launch_plan(
        &f.session,
        &runtime,
        &f.git,
        LaunchPlanRequest {
            access,
            agent: Some(&AgentName::new("codex").unwrap()),
            other_guest_paths: vec![],
            checkouts: &[],
        },
    )
    .unwrap()
    .unwrap()
}
pub(super) struct Runtime {
    caps: Capabilities,
    pub calls: AtomicUsize,
}
impl Runtime {
    pub fn new(mounts: bool) -> Self {
        Self {
            caps: Capabilities {
                arbitrary_host_mounts: mounts,
                kit_declarative: !mounts,
                has_image_store: mounts,
                image_acquisition: if mounts {
                    ImageAcquisition::Build
                } else {
                    ImageAcquisition::Kit
                },
                per_launch_vm_settings: false,
                reports_resource_stats: false,
            },
            calls: AtomicUsize::new(0),
        }
    }
}
impl AgentRuntimeEngine for Runtime {
    fn protected_git_view(&self) -> bool {
        true
    }
    fn probe_agent_cli_version(
        &self,
        _: &str,
        _: &awman::engine::agent::definition::CliMajorRequirement,
    ) -> awman::engine::container::agent_version::CliVersionStatus {
        awman::engine::container::agent_version::CliVersionStatus::Unknown {
            reason: "test runtime".into(),
        }
    }
    fn remove_agent_checked(
        &self,
        handle: &awman::data::session::AgentHandle,
        execution: &str,
    ) -> Result<(), awman::engine::error::EngineError> {
        let _ = (handle, execution);
        Err(awman::engine::error::EngineError::NotImplemented(
            "identity-checked agent removal",
        ))
    }
    fn import_image_in(
        &self,
        request: &awman::engine::agent_runtime::ImageImportRequest,
        env: &awman::data::config::env::EnvSnapshot,
        sink: &mut dyn awman::data::message::UserMessageSink,
        cancel: &awman::engine::oci::CancelToken,
    ) -> Result<awman::engine::agent_runtime::ImportedImage, awman::engine::error::EngineError>
    {
        let _ = env;
        self.import_image_cancellable(request, sink, cancel)
    }
    fn runtime_name(&self) -> &'static str {
        "recording"
    }
    fn display_name(&self) -> &'static str {
        "recording"
    }
    fn capabilities(&self) -> &Capabilities {
        &self.caps
    }
    fn is_available(&self) -> bool {
        true
    }
    fn ready_agent(
        &self,
        _: &str,
        _: ReadyAgentOptions,
        _: &mut dyn awman::data::message::UserMessageSink,
    ) -> Result<(), EngineError> {
        panic!("preflight must precede preparation")
    }
    fn image_exists(&self, _: &str) -> Result<bool, EngineError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        Ok(true)
    }
    /// This runtime cannot read image metadata: a repository launch keeps
    /// its installed images with a warning (a project-owned or pinned run
    /// would fail closed as unverifiable).
    fn inspect_image(
        &self,
        _: &str,
    ) -> Result<Option<awman::engine::container::runtime::ImageMetadata>, EngineError> {
        Err(EngineError::UnsupportedOnRuntime {
            runtime: "docker",
            operation: "image inspection",
        })
    }
    fn image_home_dir(&self, _: &str) -> Result<Option<String>, EngineError> {
        Ok(Some("/home/awman".into()))
    }
    fn build_image(&self, _: &BuildRequest, _: &mut dyn FnMut(&str)) -> Result<(), EngineError> {
        panic!("preflight must precede image builds")
    }
    fn build(&self, _: ResolvedAgentOptions) -> Result<Box<dyn AgentInstance>, EngineError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        panic!("no agent starts in this component suite")
    }
    fn list_running(&self, _: &Session) -> Result<Vec<AgentHandle>, EngineError> {
        unreachable!()
    }
    fn list_running_all(&self) -> Result<Vec<AgentHandle>, EngineError> {
        unreachable!()
    }
    fn list_running_with_name_prefix(&self, _: &str) -> Result<Vec<AgentHandle>, EngineError> {
        unreachable!()
    }
    fn stats(&self, _: &AgentHandle) -> Result<AgentStats, EngineError> {
        unreachable!()
    }
    fn stop(&self, _: &AgentHandle) -> Result<(), EngineError> {
        unreachable!()
    }
    fn attach(&self, _: &AgentHandle) -> Result<Box<dyn AgentInstance>, EngineError> {
        unreachable!()
    }
}
#[test]
fn two_repositories_have_exact_mounts_and_primary_subdirectory() {
    let s = crate::support::sandbox("command::project::launch_plan::two_repositories_have_exact_mounts_and_primary_subdirectory");
    let f = fixture(&s, true, true);
    let p = plan(&f, WorkspaceAccess::ReadWrite);
    assert_eq!(p.primary_cwd(), PathBuf::from("/workspace/repos/api/src"));
    assert_eq!(
        p.repos()
            .iter()
            .map(|r| r.guest_path.clone())
            .collect::<Vec<_>>(),
        vec![
            PathBuf::from("/workspace/repos/api"),
            PathBuf::from("/workspace/repos/web")
        ]
    );
    assert!(p
        .repos()
        .iter()
        .all(|r| r.host_path != s.work() && r.host_path == r.original_root));
    assert_eq!(
        p.setup_mount().unwrap().guest_path,
        PathBuf::from("/awman/project")
    );
    assert_eq!(
        p.guest_path_for(&f.pin.bindings[1].host_root.join("package.json")),
        Some(PathBuf::from("/workspace/repos/web/package.json"))
    );
    let view = ProjectLaunchView::new(
        p.clone(),
        "codex",
        p.primary_cwd(),
        WorkspaceAccess::ReadWrite,
    )
    .unwrap();
    assert_eq!(view.additional_dirs().len(), 3); // full primary root, secondary, setup
    assert_eq!(
        ResolvedProjectWorkspace::from_persisted(&p.to_persisted()).unwrap(),
        *p
    );
}
#[test]
fn missing_second_repository_and_unsupported_backend_fail_before_start() {
    let s=crate::support::sandbox("command::project::launch_plan::missing_second_repository_and_unsupported_backend_fail_before_start");
    let f = fixture(&s, false, false);
    let unsupported = Runtime::new(false);
    let request = || LaunchPlanRequest {
        access: WorkspaceAccess::ReadWrite,
        agent: None,
        other_guest_paths: vec![],
        checkouts: &[],
    };
    assert!(matches!(
        resolve_launch_plan(&f.session, &unsupported, &f.git, request()),
        Err(awman::command::error::CommandError::ProjectRuntimeUnsupported { .. })
    ));
    assert_eq!(unsupported.calls.load(Ordering::SeqCst), 0);
    let runtime = Runtime::new(true);
    std::fs::rename(&f.pin.bindings[1].host_root, s.work().join("removed")).unwrap();
    assert!(resolve_launch_plan(&f.session, &runtime, &f.git, request()).is_err());
    assert_eq!(runtime.calls.load(Ordering::SeqCst), 0);
}
#[test]
fn denied_second_binding_and_overlays_are_not_partial_launches() {
    let s=crate::support::sandbox("command::project::launch_plan::denied_second_binding_and_overlays_are_not_partial_launches");
    let f = fixture(&s, true, false);
    let mut pin = f.pin.clone();
    pin.bindings[1].authority = MountAuthority::exact_workdir(&pin.bindings[0].host_root).unwrap();
    assert!(ResolvedProjectWorkspace::build(ProjectWorkspaceInput {
        pin: &pin,
        access: WorkspaceAccess::ReadWrite,
        project_dockerfile_override: None,
        agent: None,
        other_guest_paths: &[]
    })
    .is_err());
    let runtime = Runtime::new(true);
    for guest in ["/workspace", "/workspace/repos/web/src", "/awman/project"] {
        let result = resolve_launch_plan(
            &f.session,
            &runtime,
            &f.git,
            LaunchPlanRequest {
                access: WorkspaceAccess::ReadWrite,
                agent: None,
                other_guest_paths: vec![guest.into()],
                checkouts: &[],
            },
        );
        assert!(result.is_err());
    }
    assert_eq!(runtime.calls.load(Ordering::SeqCst), 0);
}
#[test]
fn escaped_subdirectory_and_replaced_source_are_refused() {
    let s = crate::support::sandbox(
        "command::project::launch_plan::escaped_subdirectory_and_replaced_source_are_refused",
    );
    let f = fixture(&s, true, false);
    let p = plan(&f, WorkspaceAccess::ReadWrite);
    let mut pin = f.pin.clone();
    pin.subdir = Some("../web".into());
    assert!(ResolvedProjectWorkspace::build(ProjectWorkspaceInput {
        pin: &pin,
        access: WorkspaceAccess::ReadWrite,
        project_dockerfile_override: None,
        agent: None,
        other_guest_paths: &[]
    })
    .is_err());
    #[cfg(unix)]
    {
        let root = &f.pin.bindings[1].host_root;
        std::fs::rename(root, s.work().join("saved-web")).unwrap();
        std::os::unix::fs::symlink(&f.pin.bindings[0].host_root, root).unwrap();
        assert!(p.verify_sources().is_err());
        assert!(ResolvedProjectWorkspace::from_persisted(&p.to_persisted()).is_err());
    }
}

#[test]
fn single_repository_named_layout_and_host_overlap_are_explicit() {
    let s=crate::support::sandbox("command::project::launch_plan::single_repository_named_layout_and_host_overlap_are_explicit");
    let f = fixture(&s, false, false);
    let mut pin = f.pin.clone();
    pin.bindings.truncate(1);
    let build = |pin: &ProjectPin| {
        ResolvedProjectWorkspace::build(ProjectWorkspaceInput {
            pin,
            access: WorkspaceAccess::ReadWrite,
            project_dockerfile_override: None,
            agent: None,
            other_guest_paths: &[],
        })
    };
    let p = build(&pin).unwrap();
    assert_eq!(p.repos().len(), 1);
    assert_eq!(
        p.primary_cwd(),
        std::path::Path::new("/workspace/repos/api")
    );
    let mut overlapping = f.pin.clone();
    overlapping.bindings[1].host_root = overlapping.bindings[0].host_root.join("src");
    overlapping.bindings[1].authority =
        MountAuthority::exact_workdir(&overlapping.bindings[1].host_root).unwrap();
    assert!(build(&overlapping).is_err());
    let mut denied = f.pin.clone();
    denied.subdir = Some("src".into());
    #[cfg(unix)]
    {
        std::fs::remove_dir_all(denied.primary_binding().host_root.join("src")).unwrap();
        std::os::unix::fs::symlink(s.home(), denied.primary_binding().host_root.join("src"))
            .unwrap();
        let p = build(&denied).unwrap();
        assert!(p.verify_sources().is_err());
    }
}

#[cfg(unix)]
#[test]
fn unreadable_second_repository_refuses_the_whole_launch() {
    use std::os::unix::fs::PermissionsExt;
    let s = crate::support::sandbox(
        "command::project::launch_plan::unreadable_second_repository_refuses_the_whole_launch",
    );
    let f = fixture(&s, false, false);
    let root = &f.pin.bindings[1].host_root;
    let original = std::fs::metadata(root).unwrap().permissions();
    std::fs::set_permissions(root, std::fs::Permissions::from_mode(0o000)).unwrap();
    let runtime = Runtime::new(true);
    let result = resolve_launch_plan(
        &f.session,
        &runtime,
        &f.git,
        LaunchPlanRequest {
            access: WorkspaceAccess::ReadWrite,
            agent: None,
            other_guest_paths: vec![],
            checkouts: &[],
        },
    );
    std::fs::set_permissions(root, original).unwrap();
    assert!(result.is_err());
    assert_eq!(runtime.calls.load(Ordering::SeqCst), 0);
}

#[test]
fn verified_worktrees_keep_slug_paths_and_pin_git_metadata_read_only() {
    use awman::engine::container::options::{project_workspace_options, ResolvedContainerOptions};
    let s=crate::support::sandbox("command::project::launch_plan::verified_worktrees_keep_slug_paths_and_pin_git_metadata_read_only");
    let f = fixture(&s, false, false);
    let mut checkouts = vec![];
    for binding in &f.pin.bindings {
        let run = s.work().join(format!("wt-{}", binding.slug));
        s.command("git")
            .args(["worktree", "add", "--detach", run.to_str().unwrap(), "HEAD"])
            .current_dir(&binding.host_root)
            .run()
            .assert_success();
        let common = f
            .git
            .validate_worktree_owner(&binding.host_root, &run)
            .unwrap();
        checkouts.push(RepoCheckout {
            binding: binding.id,
            original_root: binding.host_root.clone(),
            run_checkout: run,
            branch: "HEAD".into(),
            base: None,
            git_common_dir: common,
            created_by_run: true,
        });
    }
    let runtime = Runtime::new(true);
    let result = resolve_launch_plan(
        &f.session,
        &runtime,
        &f.git,
        LaunchPlanRequest {
            access: WorkspaceAccess::ReadOnly,
            agent: None,
            other_guest_paths: vec![],
            checkouts: &checkouts,
        },
    );
    if cfg!(windows) {
        let error = result.unwrap_err();
        assert_eq!(error.code(), "project_workspace_invalid");
        assert!(error.to_string().contains("unsupported on Windows"));
        return;
    }
    let p = result.unwrap().unwrap();
    assert!(p
        .repos()
        .iter()
        .all(|r| r.host_path != r.original_root && r.git_dirs.len() == 1));
    assert_eq!(
        p.primary_cwd(),
        std::path::Path::new("/workspace/repos/api")
    );
    let view = ProjectLaunchView::new(
        p.clone(),
        "codex",
        p.primary_cwd(),
        WorkspaceAccess::ReadOnly,
    )
    .unwrap();
    let options =
        ResolvedContainerOptions::resolve_in(project_workspace_options(&view), &f.env).unwrap();
    assert_eq!(options.overlays.len(), 4);
    assert!(options
        .overlays
        .iter()
        .all(|o| o.permission == awman::engine::container::OverlayPermission::ReadOnly));
    assert_eq!(
        ResolvedProjectWorkspace::from_persisted(&p.to_persisted()).unwrap(),
        *p
    );

    // The binding may itself already be a linked worktree. Preserve explicit
    // metadata mounts even though run_checkout and original_root are equal.
    let mut linked_pin = f.pin.clone();
    let mut linked_checkouts = vec![];
    for (binding, checkout) in linked_pin.bindings.iter_mut().zip(&checkouts) {
        binding.host_root = checkout.run_checkout.clone();
        binding.authority = MountAuthority::local_invocation(&binding.host_root);
        linked_checkouts.push(RepoCheckout {
            binding: binding.id,
            original_root: binding.host_root.clone(),
            run_checkout: binding.host_root.clone(),
            branch: "HEAD".into(),
            base: None,
            git_common_dir: checkout.git_common_dir.clone(),
            created_by_run: false,
        });
    }
    linked_pin.setup_root = SetupRoot::Repo {
        root: linked_pin.primary_binding().host_root.clone(),
    };
    let linked = ResolvedProjectWorkspace::build(ProjectWorkspaceInput {
        pin: &linked_pin,
        access: WorkspaceAccess::ReadOnly,
        project_dockerfile_override: None,
        agent: None,
        other_guest_paths: &[],
    })
    .unwrap()
    .rerooted(&linked_checkouts)
    .unwrap();
    assert!(linked
        .repos()
        .iter()
        .all(|r| r.host_path == r.original_root && !r.git_dirs.is_empty()));
    assert_eq!(
        ResolvedProjectWorkspace::from_persisted(&linked.to_persisted()).unwrap(),
        linked
    );
}

#[test]
fn exclusion_options_follow_the_selected_binding_and_access_in_both_setup_modes() {
    use awman::data::workspace::{resolve_workspace_exclusions, WorkspaceExclusionRequest};
    use awman::engine::container::options::{
        project_workspace_options, ContainerOption, ResolvedContainerOptions,
    };
    for owned in [false, true] {
        let s = crate::support::sandbox("command::project::launch_plan::exclusion_options_follow_the_selected_binding_and_access_in_both_setup_modes");
        let mut f = fixture(&s, owned, true);
        f.session
            .add_overrides(awman::data::config::ConfigOverrides(vec![(
                "workspace.excludedDirs".into(),
                serde_json::json!(["node_modules"]),
            )]))
            .unwrap();
        let full = plan(&f, WorkspaceAccess::ReadWrite);
        for repo in full.repos() {
            std::fs::create_dir(repo.host_path.join("node_modules")).unwrap();
        }
        let (selected, cwd) = full
            .step_view(
                Some("web"),
                Some(&["web".into()]),
                WorkspaceAccess::ReadOnly,
            )
            .unwrap();
        let view = ProjectLaunchView::new(
            Arc::new(selected),
            "codex",
            &cwd.unwrap(),
            WorkspaceAccess::ReadOnly,
        )
        .unwrap();
        assert!(!project_workspace_options(&view)
            .iter()
            .any(|o| matches!(o, ContainerOption::WorkspaceExclusions(_))));
        let declarations = f.session.workspace_exclusion_declarations().unwrap();
        let mounts = view.exclusion_mounts();
        let resolution = resolve_workspace_exclusions(WorkspaceExclusionRequest {
            declarations: &declarations,
            mounts: &mounts,
            overlays: &[],
            invoking_cwd: f.session.working_dir(),
        })
        .unwrap();
        assert_eq!(resolution.plans().len(), 1);
        let target_plan = &resolution.plans()[0];
        assert_eq!(target_plan.host_root(), view.plan().repos()[0].host_path);
        assert_eq!(target_plan.access(), WorkspaceAccess::ReadOnly);
        assert_eq!(
            target_plan.targets()[0].guest_target(),
            std::path::Path::new("/workspace/repos/web/node_modules")
        );
        let view = view
            .with_workspace_exclusions(resolution.into_plans())
            .unwrap();
        let options = project_workspace_options(&view);
        assert_eq!(
            options
                .iter()
                .filter(|o| matches!(o, ContainerOption::WorkspaceExclusions(_)))
                .count(),
            1
        );
        let resolved = ResolvedContainerOptions::resolve(options).unwrap();
        assert_eq!(resolved.workspace_exclusions, view.workspace_exclusions());
        assert!(resolved.read_only_workspace);
        assert_eq!(
            resolved.workspace_exclusions[0].binding(),
            Some(view.plan().repos()[0].binding)
        );
        s.finish();
    }
}
