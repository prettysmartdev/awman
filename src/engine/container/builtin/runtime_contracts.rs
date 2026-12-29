//! Backend policy against a controlled transport: no hypervisor or provider.
use super::{backend::BuiltinBackend, driver::*, naming, paths::BuiltinPaths};
use crate::{
    data::session::AgentHandle,
    engine::{
        agent_runtime::{AgentStats, StopOutcome, StopRequest},
        container::{backend::ContainerBackend, runtime::BuiltinRuntimeSettings},
        error::EngineError,
    },
};
use std::{
    path::PathBuf,
    sync::{Arc, Mutex},
    time::Duration,
};

#[derive(Default)]
struct Driver(
    Mutex<Option<SandboxSummary>>,
    std::sync::atomic::AtomicBool,
    /// The next stop hangs until this is released.
    Mutex<Option<std::sync::mpsc::Receiver<()>>>,
);
impl SandboxDriver for Driver {
    fn hypervisor_available(&self) -> Result<(), EngineError> {
        Ok(())
    }
    fn create(&self, spec: SandboxSpec) -> Result<(), EngineError> {
        *self.0.lock().unwrap() = Some(SandboxSummary {
            handle: AgentHandle {
                id: spec.name,
                name: spec.labels[naming::LABEL_NAME].clone(),
                image_tag: spec.image,
                started_at: awman_time::Utc::now(),
            },
            labels: spec.labels,
            stopped: false,
        });
        Ok(())
    }
    fn get(&self, id: &str) -> Result<SandboxSummary, EngineError> {
        self.0
            .lock()
            .unwrap()
            .clone()
            .filter(|s| s.handle.id == id)
            .ok_or_else(|| EngineError::AgentNotFound { id: id.into() })
    }
    fn list(&self) -> Result<Vec<SandboxSummary>, EngineError> {
        if self.1.load(std::sync::atomic::Ordering::Relaxed) {
            return Err(EngineError::Other("catalog unavailable".into()));
        }
        Ok(self.0.lock().unwrap().clone().into_iter().collect())
    }
    fn exec(&self, _: &str, _: ExecRequest) -> Result<ExecSession, EngineError> {
        unreachable!()
    }
    fn finish_owned(
        &self,
        _: &str,
        owner: &str,
        _: Duration,
        remove: bool,
    ) -> Result<(), EngineError> {
        if let Some(released) = self.2.lock().unwrap().take() {
            let _ = released.recv();
        }
        let mut state = self.0.lock().unwrap();
        if let Some(current) = state.as_mut() {
            naming::check_owner(&current.labels, owner)?;
            current.stopped = true;
            if remove {
                *state = None;
            }
        }
        Ok(())
    }
    fn remove_stopped_checked(
        &self,
        handle: &AgentHandle,
        owner: &str,
        execution: &str,
    ) -> Result<(), EngineError> {
        let mut state = self.0.lock().unwrap();
        if let Some(current) = state.as_ref() {
            naming::check_owner(&current.labels, owner)?;
            if !current.stopped
                || current.handle.started_at != handle.started_at
                || current.handle.name != handle.name
                || current
                    .labels
                    .get("awman.profile-execution")
                    .map(String::as_str)
                    != Some(execution)
            {
                return Err(EngineError::Other(
                    "sandbox generation or execution changed".into(),
                ));
            }
        }
        *state = None;
        Ok(())
    }
    fn remove_stopped(&self, _: &str, owner: &str) -> Result<(), EngineError> {
        let mut state = self.0.lock().unwrap();
        if let Some(current) = state.as_ref() {
            naming::check_owner(&current.labels, owner)?;
            if !current.stopped {
                return Err(EngineError::Other("still running".into()));
            }
        }
        *state = None;
        Ok(())
    }
    fn stats(&self, _: &str) -> Result<AgentStats, EngineError> {
        Err(EngineError::Other("no metrics".into()))
    }
    fn image_config(&self, _: &str) -> Result<Option<SandboxImageConfig>, EngineError> {
        Ok(Some(SandboxImageConfig::default()))
    }
    fn import_archive(&self, _: PathBuf, _: String) -> Result<(), EngineError> {
        unreachable!()
    }
    fn remove_image(&self, _: &str) -> Result<(), EngineError> {
        unreachable!()
    }
}

#[test]
fn project_recovery_inspects_other_owners_and_stopped_sandboxes() {
    let s = awman_test_support::TestSandbox::new();
    let driver = Arc::new(Driver::default());
    let backend = backend(&s, driver.clone());
    let project = crate::data::project::ProjectId::new();
    assert!(!backend.project_resources_present(project).unwrap());
    *driver.0.lock().unwrap() = Some(SandboxSummary {
        handle: AgentHandle {
            id: "previous-run".into(),
            name: "previous-run".into(),
            image_tag: "fixture".into(),
            started_at: awman_time::Utc::now(),
        },
        labels: [
            ("awman.project".into(), project.to_string()),
            (naming::LABEL_OWNER.into(), "another-instance".into()),
        ]
        .into(),
        stopped: false,
    });
    assert!(backend.project_resources_present(project).unwrap());
    driver.0.lock().unwrap().as_mut().unwrap().stopped = true;
    assert!(backend.project_resources_present(project).unwrap());
    assert!(!backend
        .project_resources_present(crate::data::project::ProjectId::new())
        .unwrap());
    *driver.0.lock().unwrap() = None;
    assert!(!backend.project_resources_present(project).unwrap());
    driver.1.store(true, std::sync::atomic::Ordering::Relaxed);
    assert!(backend.project_resources_present(project).is_err());
}

#[test]
fn project_endpoint_tracks_the_builtin_state_directory_across_restarts() {
    let s = awman_test_support::TestSandbox::new();
    let driver = Arc::new(Driver::default());
    let first = backend(&s, driver.clone())
        .project_runtime_endpoint()
        .unwrap();
    let mut restarted = backend(&s, driver);
    restarted.owner = "new-process".into();
    assert_eq!(first, restarted.project_runtime_endpoint().unwrap());
    let other = s.work().join("other-state");
    std::fs::create_dir(&other).unwrap();
    restarted.paths.home = other.clone();
    let second = restarted.project_runtime_endpoint().unwrap();
    assert_ne!(first, second);
    std::fs::rename(&other, s.work().join("old-state")).unwrap();
    std::fs::create_dir(&other).unwrap();
    assert_ne!(second, restarted.project_runtime_endpoint().unwrap());
    std::fs::remove_dir(&other).unwrap();
    assert!(restarted.project_runtime_endpoint().is_err());
}

#[test]
fn phase_launch_contract_carries_grace_and_spooled_transcript() {
    use crate::engine::container::{
        options::ResolvedContainerOptions, phase_step::PhaseStepContainerSpec,
    };
    let s = awman_test_support::TestSandbox::new();
    let driver = Arc::new(Driver::default());
    let backend = backend(&s, driver);
    let settings = crate::data::config::builtin_launch::BuiltinLaunchSettings::default();
    let env = Default::default();
    let spec = PhaseStepContainerSpec {
        host_access: false,
        private_git: None,
        builtin_launch: Some(&settings),
        image: "fixture",
        workdir: &s.work(),
        overlays: &[],
        env: &env,
        literal_env: &Default::default(),
        command: "quiet command",
        step_env: None,
    };
    let snapshot = crate::data::config::env::EnvSnapshot::with_overrides([(
        "AWMAN_HOME",
        s.awman_home().to_str().unwrap(),
    )]);
    let options = ResolvedContainerOptions::resolve_in(spec.options(), &snapshot).unwrap();
    let plan = backend.plan(options).unwrap();
    assert_eq!(plan.startup_grace, Some(Duration::MAX));
    let expected = (0..250)
        .map(|n| format!("line-{n:03}\n"))
        .collect::<String>();
    plan.output_tail.push_bytes(expected.as_bytes());
    assert_eq!(plan.output_tail.snapshot().len(), 100);
    assert_eq!(plan.output_tail.snapshot_text(), expected);
}

fn backend(s: &awman_test_support::TestSandbox, driver: Arc<Driver>) -> BuiltinBackend {
    BuiltinBackend {
        driver,
        paths: BuiltinPaths {
            home: s.awman_home().to_owned(),
        },
        settings: BuiltinRuntimeSettings {
            state_dir: s.awman_home().to_owned(),
            ambient_overrides: vec![],
            test_isolation: false,
        },
        owner: "test-owner".into(),
        background_env: Mutex::new(Default::default()),
        notices: Mutex::new(vec![]),
        cancel_grace: Duration::ZERO,
    }
}

#[test]
fn explicit_stop_deletes_the_sandbox_and_checks_its_generation_and_owner() {
    let s = awman_test_support::TestSandbox::new();
    let driver = Arc::new(Driver::default());
    let backend = backend(&s, driver.clone());
    let name = "awman-profile-owned";
    let labels = naming::labels(
        name,
        "test-owner/generation",
        naming::LaunchLabels {
            vcpus: 1,
            memory_mib: 512,
            network_mode: "none",
        },
        &[],
    )
    .unwrap();
    *driver.0.lock().unwrap() = Some(SandboxSummary {
        handle: AgentHandle {
            id: naming::sandbox_name_for(name),
            name: name.into(),
            image_tag: "fixture".into(),
            started_at: awman_time::Utc::now(),
        },
        labels,
        stopped: false,
    });
    let original = driver.list().unwrap()[0].handle.clone();
    // A profile check knows only the configured name, not the sandbox id.
    let by_name = AgentHandle {
        id: name.into(),
        ..original.clone()
    };
    assert_eq!(
        backend
            .resource_label(&by_name, naming::LABEL_NAME)
            .unwrap()
            .as_deref(),
        Some(name)
    );
    assert!(backend.remove_agent(&original.id).is_err());
    // Awman itself ends a session without deleting it; it stays listed.
    driver
        .finish_owned(&original.id, "test-owner/generation", Duration::ZERO, false)
        .unwrap();
    assert!(driver.get(&original.id).unwrap().stopped);
    assert!(!backend.inspect(&original).unwrap().running);
    assert_eq!(backend.list_stopped().unwrap().len(), 1);
    assert!(backend.list_running_all().unwrap().is_empty());
    assert_eq!(
        backend.list_all_with_name_prefix("awman-").unwrap().len(),
        1
    );
    assert!(backend
        .list_all_with_name_prefix("other-")
        .unwrap()
        .is_empty());
    assert_eq!(
        backend
            .list_all_with_label(naming::LABEL_NAME, name)
            .unwrap()
            .len(),
        1
    );
    assert!(backend
        .list_all_with_label(naming::LABEL_NAME, "awman")
        .unwrap()
        .is_empty());
    assert!(driver.remove_stopped(&original.id, "wrong-owner").is_err());
    {
        let mut state = driver.0.lock().unwrap();
        let current = state.as_mut().unwrap();
        current.handle.started_at += awman_time::Duration::seconds(1);
        current
            .labels
            .insert(naming::LABEL_OWNER.into(), "test-owner/replacement".into());
        current.stopped = false;
    }
    assert!(matches!(
        backend.stop(&original, &StopRequest::graceful()),
        Err(EngineError::BuiltinAgentReplaced { .. })
    ));
    assert!(!driver.get(&original.id).unwrap().stopped);
    assert!(driver
        .finish_owned(&original.id, "test-owner/generation", Duration::ZERO, true)
        .is_err());
    let replacement = driver.get(&original.id).unwrap().handle;
    driver
        .finish_owned(
            &replacement.id,
            "test-owner/replacement",
            Duration::ZERO,
            false,
        )
        .unwrap();
    assert!(backend
        .remove_agent_checked(&original, "old-execution")
        .is_err());
    assert!(driver.get(&replacement.id).unwrap().stopped);
    // An explicit stop deletes the sandbox, and one that is gone is stopped.
    for _ in 0..2 {
        assert_eq!(
            backend
                .stop(&replacement, &StopRequest::graceful())
                .unwrap(),
            StopOutcome::Gone
        );
        backend.remove_agent(&replacement.id).unwrap();
    }
    assert!(matches!(
        driver.get(&replacement.id),
        Err(EngineError::AgentNotFound { .. })
    ));
}

#[test]
fn a_hung_stop_is_not_confirmed_at_the_requests_deadline() {
    let s = awman_test_support::TestSandbox::new();
    let driver = Arc::new(Driver::default());
    let backend = backend(&s, driver.clone());
    let name = "awman-hung";
    let labels = naming::labels(
        name,
        "test-owner/generation",
        naming::LaunchLabels {
            vcpus: 1,
            memory_mib: 512,
            network_mode: "none",
        },
        &[],
    )
    .unwrap();
    let handle = AgentHandle {
        id: naming::sandbox_name_for(name),
        name: name.into(),
        image_tag: "fixture".into(),
        started_at: awman_time::Utc::now(),
    };
    *driver.0.lock().unwrap() = Some(SandboxSummary {
        handle: handle.clone(),
        labels,
        stopped: false,
    });
    let (release, released) = std::sync::mpsc::channel();
    *driver.2.lock().unwrap() = Some(released);
    let started = std::time::Instant::now();
    let outcome = backend
        .stop(&handle, &StopRequest::kill(Duration::from_millis(200)))
        .unwrap();
    assert!(
        matches!(outcome, StopOutcome::NotConfirmed { .. }),
        "{outcome:?}"
    );
    assert!(started.elapsed() < Duration::from_secs(5));
    release.send(()).unwrap();
}

#[test]
fn project_translation_preserves_all_mounts_cwd_and_read_only_access() {
    use crate::data::{mount_authority::MountAuthority, project::*, workspace::WorkspaceAccess};
    use crate::engine::container::{
        options::{
            project_workspace_options, ContainerOption, Entrypoint, ImageRef,
            ResolvedContainerOptions,
        },
        phase_step::{PhaseStepContainerSpec, ProjectPhaseSpec},
    };
    use awman_test_support::{TestCase, TestSandbox};
    let s=TestSandbox::for_test(TestCase::component("engine::container::builtin::runtime_contracts::project_translation_preserves_all_mounts_cwd_and_read_only_access"));
    let mut bindings = vec![];
    for slug in ["api", "web"] {
        let root = s.work().join(slug);
        std::fs::create_dir(&root).unwrap();
        bindings.push(PinnedBinding {
            id: RepoBindingId::new(),
            slug: RepoSlug::parse(slug).unwrap(),
            mount_scope: BindingMountScope::Directory,
            host_root: root.clone(),
            authority: MountAuthority::exact_workdir(&root).unwrap(),
            is_git: false,
        });
    }
    let id = ProjectId::new();
    let name = ProjectName::parse("Payments").unwrap();
    let dir = ProjectDirName::derive(&name, id, &[]);
    let root = s.awman_home().join("projects").join(dir.as_str());
    std::fs::create_dir_all(&root).unwrap();
    let pin = ProjectPin {
        project_id: id,
        name,
        dir_name: dir.clone(),
        config_revision: ProjectRevision::of_bytes(b"{}"),
        metadata_digest: "test".into(),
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
    let p = Arc::new(
        ResolvedProjectWorkspace::build(ProjectWorkspaceInput {
            pin: &pin,
            access: WorkspaceAccess::ReadOnly,
            project_dockerfile_override: None,
            agent: None,
            other_guest_paths: &[],
        })
        .unwrap(),
    );
    let view = ProjectLaunchView::new(
        p,
        "codex",
        std::path::Path::new("/workspace/repos/api"),
        WorkspaceAccess::ReadOnly,
    )
    .unwrap();
    let launch = crate::data::config::builtin_launch::BuiltinLaunchSettings::default();
    let env = crate::data::config::env::EnvSnapshot::with_overrides([
        ("AWMAN_HOME", s.awman_home().to_str().unwrap()),
        ("HOME", s.home().to_str().unwrap()),
    ]);
    let mut options = project_workspace_options(&view);
    options.extend([
        ContainerOption::Image(ImageRef::new("fixture")),
        ContainerOption::Entrypoint(Entrypoint::new(["true"])),
        ContainerOption::BuiltinLaunch(launch.clone()),
    ]);
    let b = backend(&s, Arc::new(Driver::default()));
    let plan = b
        .plan(ResolvedContainerOptions::resolve_in(options, &env).unwrap())
        .unwrap();
    assert_eq!(plan.command.cwd.as_deref(), Some("/workspace/repos/api"));
    assert_eq!(plan.spec.mounts.len(), 3);
    assert!(plan.spec.mounts.iter().all(|m| m.read_only));
    assert!(plan
        .spec
        .mounts
        .iter()
        .any(|m| m.guest == "/workspace/repos/web"));
    assert!(plan.spec.mounts.iter().all(|m| m.host != s.work()));
    assert_eq!(plan.spec.tmpfs, vec!["/tmp"]);
    plan.spec.check().unwrap();
    let mut duplicate = plan.spec.clone();
    duplicate.mounts.push(duplicate.mounts[0].clone());
    assert!(duplicate.check().is_err());
    let vars = std::collections::HashMap::new();
    let spec = PhaseStepContainerSpec {
        host_access: false,
        private_git: None,
        image: "fixture",
        workdir: view.cwd(),
        overlays: &[],
        env: &vars,
        literal_env: &Default::default(),
        command: "sleep infinity",
        step_env: None,
        builtin_launch: Some(&launch),
    };
    let mut options = spec
        .project_options(&ProjectPhaseSpec {
            view: &view,
            image: "fixture",
            overlays: &[],
            env: &vars,
            builtin_launch: Some(&launch),
        })
        .unwrap();
    options.host_env = Some(env);
    options.interactive = false;
    let phase = b.plan(options).unwrap();
    assert_eq!(phase.spec.mounts.len(), 3);
    assert_eq!(phase.command.cwd, plan.command.cwd);
}
