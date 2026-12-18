//! Image preparation contracts through the combined workflow prerequisite flow.
#[cfg(test)]
mod contracts {
    use super::super::*;
    use crate::command::{
        dispatch::{catalogue::FrontendKind, Engines},
        error::CommandError,
    };
    use crate::data::{
        session::Session,
        workflow_definition::{Workflow, WorkflowFormat},
        workflow_prerequisites::{
            PrerequisiteOrigin, PrerequisiteStatus, WorkflowPrerequisiteReport,
        },
    };

    async fn prepare_images(
        engines: &Engines,
        session: &Session,
        agents: &[String],
        origin: PrerequisiteOrigin,
        check_only: bool,
        frontend: &mut dyn WorkflowPrerequisiteFrontend,
    ) -> Result<WorkflowPrerequisiteReport, CommandError> {
        let mut source = String::from("title = 'images'\n");
        for (index, agent) in agents.iter().enumerate() {
            source.push_str(&format!(
                "[[steps]]\nname = 'step-{index}'\nagent = '{agent}'\nprompt = 'literal'\n"
            ));
        }
        let workflow = Workflow::parse(&source, WorkflowFormat::Toml)?;
        let launched = workflow.launched_agents(
            None,
            &crate::data::RepoDockerfilePaths::new(session.git_root()),
        )?;
        let flags = crate::command::commands::exec_workflow::ExecWorkflowCommandFlags {
            workflow: None,
            work_item: None,
            non_interactive: false,
            plan: false,
            allow_docker: false,
            worktree: false,
            yolo: false,
            yolo_authorized: false,
            auto: false,
            auto_explicit: false,
            agent: None,
            model: None,
            launch_mode: None,
            overlay: vec![],
            agent_flags: None,
            max_concurrent: None,
            dynamic: false,
            leader: None,
            on_dirty_merge_target: None,
            on_merge_failure: None,
            on_existing_worktree: None,
            prerequisites: Default::default(),
            squad_task_prerequisites: None,
            overlay_source: crate::data::config::overlays::OverlaySource::Cli,
        };
        let plan = if origin == PrerequisiteOrigin::AssumedAll {
            WorkflowPreflightPlan::dynamic(agents.to_vec(), None, session, &flags)?
        } else {
            WorkflowPreflightPlan::for_workflow(&workflow, &launched, session, None)
        };
        // These contracts exercise image lifecycle independently of credentials.
        let mut plan = plan;
        plan.needs.needs.retain(|need| {
            matches!(
                need.prerequisite,
                crate::data::workflow_prerequisites::WorkflowPrerequisite::AgentImage { .. }
            )
        });
        let options = WorkflowPrerequisiteFlowOptions::for_session(
            session,
            FrontendKind::Cli,
            &Default::default(),
            None,
            origin,
            None,
        );
        let headless = (!frontend.can_ask_prerequisites()).then(|| options.headless.clone());
        let flow = WorkflowPrerequisiteFlow::new(engines, session, options);
        if check_only {
            return Ok(flow.preflight(&plan.needs, false));
        }
        let mut prepared = flow.prepare(&plan.needs, frontend)?;
        plan.prepare_images(
            &mut prepared.report,
            engines,
            session,
            headless,
            false,
            &Default::default(),
            frontend,
        )
        .await?;
        if origin == PrerequisiteOrigin::AssumedAll {
            prepared.narrow_to(&workflow, &launched, session, frontend)?;
        }
        frontend.show_workflow_prerequisites(&prepared.report, PrerequisiteReportNext::Decided)?;
        Ok(prepared.report)
    }
    use crate::data::{
        config::env::EnvSnapshot,
        fs::{ApiPaths, AuthPathResolver},
        message::{UserMessage, UserMessageSink},
        prompt::Prompt,
        session::SessionOpenOptions,
    };
    use crate::engine::{
        agent::AgentEngine, auth::AuthEngine, git::GitEngine, image_prep::contracts::Store,
        overlay::OverlayEngine,
    };
    use awman_test_support::{TestCase, TestSandbox};
    use std::sync::Arc;
    #[derive(Default)]
    struct Frontend {
        interactive: bool,
        accept: bool,
        asked: usize,
        reports: usize,
        observed: Vec<WorkflowPrerequisiteReport>,
    }
    impl UserMessageSink for Frontend {
        fn write_message(&mut self, _: UserMessage) {}
        fn replay_queued(&mut self) {}
    }
    impl WorkflowPrerequisiteFrontend for Frontend {
        fn can_ask_prerequisites(&self) -> bool {
            self.interactive
        }
        fn ask_prerequisite_image(&mut self, _: &Prompt<bool>) -> Result<bool, CommandError> {
            panic!("image preparation belongs to the combined prerequisite review")
        }
        fn show_workflow_prerequisites(
            &mut self,
            report: &WorkflowPrerequisiteReport,
            next: PrerequisiteReportNext,
        ) -> Result<crate::data::naming_review::PrerequisiteReviewDecision, CommandError> {
            self.reports += 1;
            self.observed.push(report.clone());
            if matches!(next, PrerequisiteReportNext::Questions { .. }) {
                assert!(self.interactive, "headless must not ask");
                self.asked += 1;
                if !self.accept {
                    return Err(CommandError::Aborted);
                }
            }
            Ok(crate::data::naming_review::PrerequisiteReviewDecision::Continue)
        }
    }

    fn build_fixture(
        s: &TestSandbox,
        agents: &[&str],
    ) -> (
        Session,
        Engines,
        Arc<crate::engine::agent::image_freshness::test_runtime::BuildRuntime>,
    ) {
        use crate::data::image_inputs::agent_inputs_hash;
        let root = s.work();
        std::fs::create_dir_all(root.join(".awman")).unwrap();
        // Exercise the configured Dockerfile and COPY inputs, not just its text.
        std::fs::write(
            root.join(".awman/config.json"),
            r#"{"runtime":{"dockerfile":"Projectfile"}}"#,
        )
        .unwrap();
        std::fs::write(root.join("Projectfile"), "FROM scratch\nCOPY tool /tool\n").unwrap();
        std::fs::write(root.join("tool"), "v1").unwrap();
        let env = EnvSnapshot::from_full_env(
            s.env()
                .iter()
                .map(|(k, v)| {
                    (
                        k.to_string_lossy().into_owned(),
                        v.to_string_lossy().into_owned(),
                    )
                })
                .collect(),
        );
        let session = Session::open_at_directory_root(
            root.clone(),
            SessionOpenOptions {
                env: Some(env.clone()),
                ..Default::default()
            },
        )
        .unwrap();
        let runtime =
            Arc::new(crate::engine::agent::image_freshness::test_runtime::BuildRuntime::default());
        let hash =
            crate::engine::image_prep::project_inputs_from_disk(&root, &root.join("Projectfile"))
                .unwrap()
                .unwrap();
        let parent = runtime.install(&session.project_image_tag(), Some(hash.as_str()));
        for agent in agents {
            let recipe = format!("FROM {}\n", session.project_image_tag());
            std::fs::write(root.join(format!(".awman/Dockerfile.{agent}")), &recipe).unwrap();
            runtime.install(
                &session.agent_image_tag(agent),
                Some(agent_inputs_hash(recipe.as_bytes(), &parent).as_str()),
            );
        }
        let auth = AuthPathResolver::at_home(s.home());
        let overlay = Arc::new(OverlayEngine::with_auth_resolver(auth.clone()));
        let engines = Engines {
            runtime: runtime.clone(),
            container_runtime: None,
            sandbox_runtime: None,
            git_engine: Arc::new(GitEngine::with_env(env.clone())),
            overlay_engine: overlay.clone(),
            auth_engine: Arc::new(AuthEngine::with_paths(
                auth,
                ApiPaths::from_env(&env).unwrap(),
            )),
            agent_engine: Arc::new(AgentEngine::new(overlay, runtime.clone())),
            workflow_state_store: Arc::new(crate::data::WorkflowStateStore::new(&session)),
            credential_monitor: None,
            global_config: Arc::new(Default::default()),
            ephemeral_secrets: Arc::new(Default::default()),
            lease_workflow_review: None,
        };
        (session, engines, runtime)
    }

    #[tokio::test]
    async fn stale_images_are_reviewed_before_building_and_fresh_images_are_reused() {
        let s = TestSandbox::for_test(TestCase::component("command::commands::workflow_prerequisites::images::contracts::stale_images_are_reviewed_before_building_and_fresh_images_are_reused"));
        let (session, engines, runtime) = build_fixture(&s, &["claude", "codex"]);
        let agents = vec!["claude".into(), "codex".into()];
        let mut frontend = Frontend {
            interactive: true,
            accept: true,
            ..Default::default()
        };
        let check = prepare_images(
            &engines,
            &session,
            &agents,
            PrerequisiteOrigin::Static,
            true,
            &mut frontend,
        )
        .await
        .unwrap();
        assert!(check.all_satisfied(), "{check:?}");
        assert!(runtime.built().is_empty());
        let path = s.work().join(".awman/Dockerfile.codex");
        let changed = format!("FROM {}\nRUN echo changed\n", session.project_image_tag());
        std::fs::write(&path, &changed).unwrap();
        for origin in [PrerequisiteOrigin::Static, PrerequisiteOrigin::AssumedAll] {
            let check = prepare_images(&engines, &session, &agents, origin, true, &mut frontend)
                .await
                .unwrap();
            assert_eq!(WorkflowPrerequisiteFlow::check_only_exit_code(&check), 1);
            assert_eq!(check.checks[0].status, PrerequisiteStatus::Satisfied);
            assert_eq!(check.checks[1].status, PrerequisiteStatus::Missing);
            assert!(check.checks[1].explanation.contains("rebuild required"));
            assert_eq!(std::fs::read_to_string(&path).unwrap(), changed);
        }
        assert!(runtime.built().is_empty(), "check-only never builds");
        frontend.accept = false;
        assert!(matches!(
            prepare_images(
                &engines,
                &session,
                &agents,
                PrerequisiteOrigin::Static,
                false,
                &mut frontend
            )
            .await,
            Err(CommandError::Aborted)
        ));
        assert!(runtime.built().is_empty(), "aborting review never builds");
        frontend.accept = true;
        let result = prepare_images(
            &engines,
            &session,
            &agents,
            PrerequisiteOrigin::Static,
            false,
            &mut frontend,
        )
        .await
        .unwrap();
        assert!(result.all_satisfied(), "{result:?}");
        assert_eq!(runtime.built(), [session.agent_image_tag("codex")]);
        assert_eq!(
            frontend.observed[0].checks[1].status,
            PrerequisiteStatus::Missing
        );
        let result = prepare_images(
            &engines,
            &session,
            &agents,
            PrerequisiteOrigin::Static,
            false,
            &mut frontend,
        )
        .await
        .unwrap();
        assert!(result.all_satisfied());
        assert_eq!(runtime.built().len(), 1);
        std::fs::remove_file(&path).unwrap();
        let check = prepare_images(
            &engines,
            &session,
            &agents,
            PrerequisiteOrigin::Static,
            true,
            &mut frontend,
        )
        .await
        .unwrap();
        assert_eq!(check.checks[1].status, PrerequisiteStatus::Missing);
        assert!(check.checks[1].explanation.contains("downloaded"));
        assert!(
            !path.exists(),
            "check-only must not download a missing recipe"
        );
        assert_eq!(runtime.built().len(), 1);
        runtime
            .images
            .lock()
            .unwrap()
            .remove(&session.project_image_tag());
        let check = prepare_images(
            &engines,
            &session,
            &agents,
            PrerequisiteOrigin::Static,
            true,
            &mut frontend,
        )
        .await
        .unwrap();
        assert!(check
            .checks
            .iter()
            .all(|check| check.status == PrerequisiteStatus::Missing
                && check.explanation.contains("run awman ready")));
        s.finish();
    }

    #[tokio::test]
    async fn project_changes_invalidate_every_agent_and_failed_refresh_stays_visible() {
        let s = TestSandbox::for_test(TestCase::component("command::commands::workflow_prerequisites::images::contracts::project_changes_invalidate_every_agent_and_failed_refresh_stays_visible"));
        let (session, engines, runtime) = build_fixture(&s, &["claude", "codex"]);
        let agents = vec!["claude".into(), "codex".into()];
        let mut frontend = Frontend::default(); // unattended refresh also works
        std::fs::write(s.work().join("tool"), "v2").unwrap();
        let report = prepare_images(
            &engines,
            &session,
            &agents,
            PrerequisiteOrigin::AssumedAll,
            true,
            &mut frontend,
        )
        .await
        .unwrap();
        assert!(report
            .checks
            .iter()
            .all(|check| check.status == PrerequisiteStatus::Missing
                && check.explanation.contains(&session.project_image_tag())));
        assert!(runtime.built().is_empty());
        let report = prepare_images(
            &engines,
            &session,
            &agents,
            PrerequisiteOrigin::AssumedAll,
            false,
            &mut frontend,
        )
        .await
        .unwrap();
        assert!(report.all_satisfied(), "{report:?}");
        assert_eq!(
            runtime.built(),
            [
                session.project_image_tag(),
                session.agent_image_tag("claude"),
                session.agent_image_tag("codex")
            ]
        );
        let tag = session.agent_image_tag("codex");
        runtime.install(&tag, None);
        runtime.fail(&tag, true);
        let old = runtime.id(&tag);
        let check = prepare_images(
            &engines,
            &session,
            &agents,
            PrerequisiteOrigin::Static,
            true,
            &mut frontend,
        )
        .await
        .unwrap();
        assert!(check.checks[1].explanation.contains("no inputs label"));
        let report = prepare_images(
            &engines,
            &session,
            &agents,
            PrerequisiteOrigin::AssumedAll,
            false,
            &mut frontend,
        )
        .await
        .unwrap();
        assert_eq!(
            runtime.id(&tag),
            old,
            "failed refresh preserves installed image"
        );
        assert_eq!(
            runtime.built().len(),
            4,
            "one refresh attempt, no missing-image retry"
        );
        assert_eq!(report.checks[1].status, PrerequisiteStatus::Missing);
        assert!(report.checks[1]
            .explanation
            .contains("continuing with the installed image"));
        runtime.fail(&tag, false);
        let report = prepare_images(
            &engines,
            &session,
            &agents,
            PrerequisiteOrigin::Static,
            false,
            &mut frontend,
        )
        .await
        .unwrap();
        assert!(report.all_satisfied());
        assert_eq!(runtime.built().len(), 5);
        s.finish();
    }
    #[tokio::test]
    async fn recipe_updates_are_previewed_without_writes_and_inspection_errors_stay_unknown() {
        use crate::data::{image_inputs::agent_inputs_hash, session::AgentName};
        use crate::engine::agent::{provision_agent_dockerfile, AgentRegistry};
        let s = TestSandbox::for_test(TestCase::component("command::commands::workflow_prerequisites::images::contracts::recipe_updates_are_previewed_without_writes_and_inspection_errors_stay_unknown"));
        let (session, engines, runtime) = build_fixture(&s, &["worker"]);
        let root = s.work();
        let definitions = root.join(".awman/agents");
        std::fs::create_dir_all(&definitions).unwrap();
        let name = AgentName::new("worker").unwrap();
        let approve = |version: &str| {
            std::fs::write(definitions.join("worker.toml"), format!("schema = 1\ndisplay_name = 'Worker'\n[run]\ncommand = ['worker']\n[image]\nneeds_node = false\ninstall = ['echo {version}']\n")).unwrap();
            let def = AgentRegistry::load_untrusted(session.env(), &name, Some(&root)).unwrap();
            AgentRegistry::record_approval(session.env(), def.definition(), Some(&root)).unwrap();
            AgentRegistry::resolve_for_session(&session, &name).unwrap()
        };
        let def = approve("v1");
        let recipes = crate::engine::agent::image_freshness::RecipeReader::repository(&root);
        let recipe_path = recipes.paths().agent_dockerfile("worker");
        std::fs::remove_file(&recipe_path).unwrap();
        provision_agent_dockerfile(&def, &recipes, &session.project_image_tag())
            .await
            .unwrap();
        let old_recipe = std::fs::read(&recipe_path).unwrap();
        let parent = runtime.id(&session.project_image_tag()).unwrap();
        runtime.install(
            &session.agent_image_tag("worker"),
            Some(agent_inputs_hash(&old_recipe, &parent).as_str()),
        );
        approve("v2");
        let agents = vec!["worker".into()];
        let mut frontend = Frontend {
            interactive: true,
            accept: true,
            ..Default::default()
        };
        let report = prepare_images(
            &engines,
            &session,
            &agents,
            PrerequisiteOrigin::Static,
            true,
            &mut frontend,
        )
        .await
        .unwrap();
        assert_eq!(report.checks[0].status, PrerequisiteStatus::Missing);
        assert_eq!(
            std::fs::read(&recipe_path).unwrap(),
            old_recipe,
            "check-only must preview the new recipe without publishing it"
        );
        assert!(runtime.built().is_empty());
        let report = prepare_images(
            &engines,
            &session,
            &agents,
            PrerequisiteOrigin::Static,
            false,
            &mut frontend,
        )
        .await
        .unwrap();
        assert!(report.all_satisfied(), "{report:?}");
        assert_ne!(std::fs::read(&recipe_path).unwrap(), old_recipe);
        assert_eq!(runtime.built(), [session.agent_image_tag("worker")]);
        // An owned Dockerfile is the effective recipe even if its definition changes.
        let owned = format!("FROM {}\nRUN echo owned\n", session.project_image_tag());
        std::fs::write(&recipe_path, &owned).unwrap();
        runtime.install(
            &session.agent_image_tag("worker"),
            Some(agent_inputs_hash(owned.as_bytes(), &parent).as_str()),
        );
        approve("v3");
        let report = prepare_images(
            &engines,
            &session,
            &agents,
            PrerequisiteOrigin::Static,
            true,
            &mut frontend,
        )
        .await
        .unwrap();
        assert!(report.all_satisfied(), "{report:?}");
        assert_eq!(std::fs::read_to_string(&recipe_path).unwrap(), owned);
        *runtime.inspection_error.lock().unwrap() = Some("cannot inspect metadata".into());
        let report = prepare_images(
            &engines,
            &session,
            &agents,
            PrerequisiteOrigin::Static,
            true,
            &mut frontend,
        )
        .await
        .unwrap();
        assert_eq!(report.checks[0].status, PrerequisiteStatus::Unknown);
        assert!(report.checks[0]
            .explanation
            .contains("cannot inspect metadata"));
        assert_eq!(runtime.built().len(), 1);
        s.finish();
    }

    #[tokio::test]
    async fn image_prerequisites_check_only_cancel_and_headless_defaults() {
        let s = TestSandbox::for_test(TestCase::component("command::commands::workflow_prerequisites::images::contracts::image_prerequisites_check_only_cancel_and_headless_defaults"));
        std::fs::create_dir_all(s.work().join(".awman")).unwrap();
        std::fs::write(s.work().join(".awman/config.json"), r#"{"runtime":{"builtin":{"builder":{"enabled":true},"imageSource":{"type":"registry"}}}}"#).unwrap();
        let env = EnvSnapshot::from_full_env(
            s.env()
                .iter()
                .map(|(k, v)| {
                    (
                        k.to_string_lossy().into_owned(),
                        v.to_string_lossy().into_owned(),
                    )
                })
                .collect(),
        );
        let session = Session::open_at_directory_root(
            s.work(),
            SessionOpenOptions {
                env: Some(env.clone()),
                ..Default::default()
            },
        )
        .unwrap();
        let runtime = Arc::new(Store::default());
        let auth = AuthPathResolver::at_home(s.home());
        let overlay = Arc::new(OverlayEngine::with_auth_resolver(auth.clone()));
        let engines = Engines {
            runtime: runtime.clone(),
            container_runtime: None,
            sandbox_runtime: None,
            git_engine: Arc::new(GitEngine::with_env(env.clone())),
            overlay_engine: overlay.clone(),
            auth_engine: Arc::new(AuthEngine::with_paths(
                auth,
                ApiPaths::from_env(&env).unwrap(),
            )),
            agent_engine: Arc::new(AgentEngine::new(overlay, runtime.clone())),
            workflow_state_store: Arc::new(crate::data::WorkflowStateStore::new(&session)),
            credential_monitor: None,
            global_config: Arc::new(Default::default()),
            ephemeral_secrets: Arc::new(Default::default()),
            lease_workflow_review: None,
        };
        let agents = vec!["claude".into(), "claude".into()];
        let mut frontend = Frontend {
            interactive: true,
            ..Default::default()
        };
        let report = prepare_images(
            &engines,
            &session,
            &agents,
            PrerequisiteOrigin::Static,
            true,
            &mut frontend,
        )
        .await
        .unwrap();
        assert_eq!(report.checks.len(), 1);
        assert_eq!(report.checks[0].status, PrerequisiteStatus::Missing);
        let mut failed = report.clone();
        failed.checks[0].explanation =
            "image build exited with code 64\nbuilder stderr: invalid Dockerfile".into();
        let error = CommandError::WorkflowPrerequisitesUnresolved {
            report: Box::new(failed),
        };
        assert!(error
            .to_string()
            .contains("builder stderr: invalid Dockerfile"));
        assert_eq!(frontend.asked, 0);
        assert!(runtime.imports.lock().unwrap().is_empty());
        assert!(matches!(
            prepare_images(
                &engines,
                &session,
                &agents,
                PrerequisiteOrigin::Static,
                false,
                &mut frontend
            )
            .await,
            Err(CommandError::Aborted)
        ));
        assert!(runtime.imports.lock().unwrap().is_empty());
        assert_eq!(frontend.asked, 1);
        for interactive in [false, true] {
            runtime.installed.lock().unwrap().clear();
            let mut frontend = Frontend {
                interactive,
                accept: true,
                ..Default::default()
            };
            let report = prepare_images(
                &engines,
                &session,
                &agents,
                PrerequisiteOrigin::Static,
                false,
                &mut frontend,
            )
            .await
            .unwrap();
            assert_eq!(report.checks[0].status, PrerequisiteStatus::Satisfied);
            assert_eq!(frontend.asked, usize::from(interactive));
            assert!(frontend.reports > 0);
        }
        assert_eq!(runtime.imports.lock().unwrap().len(), 2);
        for policy in [
            crate::command::headless::HeadlessDefaults::cli(),
            crate::command::headless::HeadlessDefaults::api(),
        ] {
            assert!(policy.prerequisite_image());
        }
        s.finish();
    }

    /// Workflow preflight prepares images without `ReadyCommand`: a missing
    /// builtin source is reported, never prompted for, and no config file is
    /// written whichever way the review is answered.
    #[tokio::test]
    async fn workflow_image_prerequisites_leave_config_unchanged_without_a_source() {
        let s = TestSandbox::for_test(TestCase::component("command::commands::workflow_prerequisites::images::contracts::workflow_image_prerequisites_leave_config_unchanged_without_a_source"));
        std::fs::create_dir_all(s.work().join(".awman")).unwrap();
        std::fs::write(s.work().join("Dockerfile.dev"), "FROM scratch\n").unwrap();
        let repo = s.work().join(".awman/config.json");
        std::fs::write(&repo, r#"{"runtime":{"builtin":{"vcpus":2}}}"#).unwrap();
        let env = EnvSnapshot::from_full_env(
            s.env()
                .iter()
                .map(|(k, v)| {
                    (
                        k.to_string_lossy().into_owned(),
                        v.to_string_lossy().into_owned(),
                    )
                })
                .collect(),
        );
        let global = crate::data::config::global_config_path(&env).unwrap();
        std::fs::create_dir_all(global.parent().unwrap()).unwrap();
        std::fs::write(&global, r#"{"runtime":{"kind":"builtin"}}"#).unwrap();
        let before = (
            std::fs::read(&repo).unwrap(),
            std::fs::read(&global).unwrap(),
        );
        let session = Session::open_at_git_root(
            s.work(),
            s.work(),
            SessionOpenOptions {
                env: Some(env.clone()),
                ..Default::default()
            },
        )
        .unwrap();
        let runtime = Arc::new(Store::default());
        let auth = AuthPathResolver::at_home(s.home());
        let overlay = Arc::new(OverlayEngine::with_auth_resolver(auth.clone()));
        let engines = Engines {
            runtime: runtime.clone(),
            container_runtime: None,
            sandbox_runtime: None,
            git_engine: Arc::new(GitEngine::with_env(env.clone())),
            overlay_engine: overlay.clone(),
            auth_engine: Arc::new(AuthEngine::with_paths(
                auth,
                ApiPaths::from_env(&env).unwrap(),
            )),
            agent_engine: Arc::new(AgentEngine::new(overlay, runtime.clone())),
            workflow_state_store: Arc::new(crate::data::WorkflowStateStore::new(&session)),
            credential_monitor: None,
            global_config: Arc::new(Default::default()),
            ephemeral_secrets: Arc::new(Default::default()),
            lease_workflow_review: None,
        };
        let agents = vec!["claude".to_string()];
        for (interactive, check_only) in [(true, true), (true, false), (false, false)] {
            let mut frontend = Frontend {
                interactive,
                accept: true,
                ..Default::default()
            };
            let outcome = prepare_images(
                &engines,
                &session,
                &agents,
                PrerequisiteOrigin::Static,
                check_only,
                &mut frontend,
            )
            .await;
            let report = match outcome {
                Ok(report) => report,
                Err(CommandError::WorkflowPrerequisitesUnresolved { report }) => *report,
                Err(other) => panic!("unexpected error: {other}"),
            };
            assert_ne!(report.checks[0].status, PrerequisiteStatus::Satisfied);
            assert!(
                report.checks[0]
                    .explanation
                    .contains(&session.agent_image_tag("claude")),
                "{}",
                report.checks[0].explanation
            );
            // Review finding 6: the public report says the source is missing
            // and names the full keys that fix it.
            let tag = session.agent_image_tag("claude");
            for needle in [
                "no image source is configured".to_string(),
                "`runtime.builtin.imageSource`".to_string(),
                format!("`runtime.builtin.images[\"{tag}\"]`"),
            ] {
                assert!(
                    report.checks[0].explanation.contains(&needle),
                    "interactive={interactive} check_only={check_only}: {needle} missing from {}",
                    report.checks[0].explanation
                );
            }
            assert_eq!(
                (
                    std::fs::read(&repo).unwrap(),
                    std::fs::read(&global).unwrap()
                ),
                before
            );
        }
        assert!(runtime.imports.lock().unwrap().is_empty());
        s.finish();
    }

    /// Pin `session` to a project-owned setup folder (a `project` setup
    /// source over the sandbox work tree), returning the folder.
    #[cfg(unix)] // named projects are Unix-only
    fn pin_project_owned(s: &TestSandbox, session: &mut Session) -> std::path::PathBuf {
        use crate::data::mount_authority::MountAuthority;
        use crate::data::project::*;
        let store = ProjectStore::from_env(session.env()).unwrap();
        let root = s.work().canonicalize().unwrap();
        let binding = RepoBinding {
            id: RepoBindingId::new(),
            slug: RepoSlug::parse("api").unwrap(),
            source: BindingSource::Local { root: root.clone() },
            mount_scope: BindingMountScope::Directory,
        };
        let record = store
            .create(NewProject {
                name: ProjectName::parse("Payments").unwrap(),
                primary_repo_id: binding.id,
                repos: vec![binding.clone()],
                setup_source: SetupSource::Project,
                default_agent: None,
            })
            .unwrap();
        let proof = crate::data::project::approval::AuthorizedProjectAccess::checked(
            &record,
            "local-owner".into(),
            crate::data::project::approval::ProjectAction::Approve,
        )
        .unwrap();
        let record = store.approve_authorized(&proof).unwrap();
        let pinned = PinnedBinding {
            id: binding.id,
            slug: binding.slug.clone(),
            mount_scope: binding.mount_scope,
            host_root: root.clone(),
            authority: MountAuthority::local_invocation(&root),
            is_git: false,
        };
        let pin = ProjectPin {
            project_id: record.metadata.id,
            name: record.metadata.name.clone(),
            dir_name: record.dir_name.clone(),
            config_revision: record.revision.clone(),
            metadata_digest: record.metadata.digest(),
            setup_source: SetupSource::Project,
            setup_root: SetupRoot::Project {
                root: record.dir.clone(),
                project_id: record.metadata.id,
                dir_name: record.dir_name.clone(),
            },
            bindings: vec![pinned.clone()],
            primary: pinned.id,
            subdir: None,
        };
        session.set_project_membership(pin.membership()).unwrap();
        session.pin_project(pin, &record).unwrap();
        record.dir
    }

    /// Round 5 finding 1: workflow prerequisites make an image ready through
    /// the one engine entry `chat` uses. A named project with project-owned
    /// setup and no base image builds its base and agent image, as a launch
    /// does, instead of being refused; a repository without its base is
    /// still refused, naming `awman ready --build`.
    #[cfg(unix)] // named projects are Unix-only
    #[tokio::test]
    async fn a_project_owned_workflow_builds_a_missing_base_like_a_launch() {
        let s = TestSandbox::for_test(TestCase::component("command::commands::workflow_prerequisites::images::contracts::a_project_owned_workflow_builds_a_missing_base_like_a_launch"));
        let (mut session, engines, runtime) = build_fixture(&s, &[]);
        runtime.images.lock().unwrap().clear();
        let folder = pin_project_owned(&s, &mut session);
        assert!(session.setup_root().is_project_owned());
        std::fs::create_dir_all(folder.join(".awman")).unwrap();
        std::fs::write(folder.join("Dockerfile.dev"), "FROM scratch\n").unwrap();
        let project_tag = session.project_image_tag();
        std::fs::write(
            folder.join(".awman/Dockerfile.claude"),
            format!("FROM {project_tag}\n"),
        )
        .unwrap();
        let agents = vec!["claude".to_string()];
        let mut frontend = Frontend {
            interactive: true,
            accept: true,
            ..Default::default()
        };
        let report = prepare_images(
            &engines,
            &session,
            &agents,
            PrerequisiteOrigin::Static,
            false,
            &mut frontend,
        )
        .await
        .unwrap();
        assert!(report.all_satisfied(), "{report:?}");
        assert_eq!(
            runtime.built(),
            [project_tag, session.agent_image_tag("claude")]
        );

        // A repository's base is `awman ready --build`'s to build.
        let (session, engines, runtime) = build_fixture(&s, &["claude"]);
        runtime
            .images
            .lock()
            .unwrap()
            .remove(&session.project_image_tag());
        let error = prepare_images(
            &engines,
            &session,
            &agents,
            PrerequisiteOrigin::Static,
            false,
            &mut frontend,
        )
        .await
        .unwrap_err();
        let CommandError::WorkflowPrerequisitesUnresolved { report } = error else {
            panic!("unexpected error: {error}");
        };
        assert!(
            report.checks[0].explanation.contains("awman ready --build"),
            "{}",
            report.checks[0].explanation
        );
        assert!(runtime.built().is_empty());
        s.finish();
    }

    /// Round 5 finding 3: a squad run admits its generated workflow and makes
    /// its images ready once. The workflow command it hands that workflow to
    /// neither admits it again (no second ACP fallback warning) nor refreshes
    /// a stale image a second time; without the caller's admission it does
    /// both. Round 6 finding 2: the caller admits through the command's own
    /// admission, and the command runs the workflow it was handed without
    /// reading the file again, even when the file changed afterwards.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_caller_admitted_workflow_is_not_admitted_or_prepared_twice() {
        use crate::command::commands::exec_workflow::{CallerAdmission, ExecWorkflowCommand};
        use crate::command::commands::Command as _;
        let s = TestSandbox::for_test(TestCase::component("command::commands::workflow_prerequisites::images::contracts::a_caller_admitted_workflow_is_not_admitted_or_prepared_twice"));
        awman_test_support::fixtures::ConfigTree::new()
            .global(serde_json::json!({"agents":{"acpFallback":"stdio"}}))
            .write(&s, None);
        let (session, engines, runtime) = build_fixture(&s, &["claude"]);
        // The installed claude image no longer matches its recipe.
        std::fs::write(
            s.work().join(".awman/Dockerfile.claude"),
            format!("FROM {}\nRUN echo changed\n", session.project_image_tag()),
        )
        .unwrap();
        let path = s.work().join("workflow.toml");
        std::fs::write(
            &path,
            "[[steps]]\nname = 'work'\nagent = 'claude'\nprompt = 'literal'\n",
        )
        .unwrap();
        let flags = crate::command::commands::exec_workflow::ExecWorkflowCommandFlags {
            workflow: Some(path.clone()),
            work_item: None,
            non_interactive: true,
            plan: false,
            allow_docker: false,
            worktree: false,
            yolo: false,
            yolo_authorized: false,
            auto: false,
            auto_explicit: false,
            agent: None,
            model: None,
            launch_mode: Some(crate::data::config::agents::LaunchMode::Acp),
            overlay: vec![],
            agent_flags: None,
            max_concurrent: None,
            dynamic: false,
            leader: None,
            on_dirty_merge_target: None,
            on_merge_failure: None,
            on_existing_worktree: None,
            prerequisites: Default::default(),
            squad_task_prerequisites: None,
            overlay_source: crate::data::config::overlays::OverlaySource::Cli,
        };
        let workflow = Workflow::load(&path).unwrap();
        let mut caller = Frontend::default();
        let command = ExecWorkflowCommand::new(flags.clone(), engines.clone(), session.clone());
        let agents = {
            let admission = command.run_admission().unwrap();
            let launched = admission.launched(&workflow).unwrap();
            let mut definitions = admission.launched_definitions(&launched).await.unwrap();
            admission
                .check(&workflow, &launched, &mut definitions, &mut caller)
                .unwrap()
        };
        drop(command);
        let run = |admitted: Option<CallerAdmission>| {
            let (flags, engines, session) = (flags.clone(), engines.clone(), session.clone());
            async move {
                use crate::command::instance::feeds::TabCommandFeeds;
                use crate::command::instance::frontend::{DialogChannels, InstanceCommandFrontend};
                let feeds = TabCommandFeeds::new();
                let log = feeds.status_log.clone();
                let (requests, _requests_rx) = std::sync::mpsc::channel();
                let (_responses, responses_rx) = std::sync::mpsc::channel();
                let (stdout, _stdout_rx) = tokio::sync::mpsc::unbounded_channel();
                let (stdin_tx, stdin_rx) = tokio::sync::mpsc::unbounded_channel();
                let frontend = InstanceCommandFrontend::new(
                    crate::command::dispatch::parsed_input::parse(
                        "exec workflow",
                        crate::command::dispatch::catalogue::CommandCatalogue::get(),
                    )
                    .unwrap(),
                    DialogChannels::new(requests, responses_rx),
                    crate::engine::agent_runtime::frontend::AgentIo {
                        stdout: stdout.clone(),
                        stderr: stdout,
                        stdin_tx,
                        stdin_rx,
                        resize: None,
                        initial_size: None,
                    },
                    feeds,
                )
                // A headless CLI: questions take the headless answers.
                .with_kind(crate::command::dispatch::catalogue::FrontendKind::Cli)
                .with_input_available(false);
                let mut command = ExecWorkflowCommand::new(flags, engines, session);
                if let Some(admitted) = admitted {
                    command = command.with_caller_admission(admitted);
                }
                // The test runtime launches no agent: the run stops at its
                // first step, after admission and image preparation.
                let _ = command.run_with_frontend(Box::new(frontend)).await;
                let output = log
                    .lock()
                    .unwrap()
                    .iter()
                    .map(|line| line.text.clone())
                    .collect::<Vec<_>>()
                    .join("\n");
                output
            }
        };
        // The file changes after admission: the command runs what was
        // admitted and never reads it again.
        std::fs::write(&path, "this is no longer a workflow").unwrap();
        let output = run(Some(CallerAdmission {
            workflow: workflow.clone(),
            agents,
            images_prepared: true,
        }))
        .await;
        assert_eq!(output.matches("acpFallback").count(), 0, "admitted again");
        assert!(!output.contains("loading workflow"), "read again: {output}");
        // The test runtime refuses every agent build ("no agents"), so
        // reaching it means the admitted step launched.
        assert!(
            output.contains("no agents"),
            "the admitted workflow ran: {output}"
        );
        assert!(runtime.built().is_empty(), "prepared again");

        // Without the caller's admission the command reads the file and does
        // both itself.
        let output = run(None).await;
        assert!(output.contains("loading workflow"), "{output}");
        std::fs::write(
            &path,
            "[[steps]]\nname = 'work'\nagent = 'claude'\nprompt = 'literal'\n",
        )
        .unwrap();
        let output = run(None).await;
        assert_eq!(output.matches("acpFallback").count(), 1);
        assert_eq!(runtime.built(), [session.agent_image_tag("claude")]);
        s.finish();
    }

    /// Round 6 finding 4: on a project-owned setup, an agent image the
    /// workflow step or a launch cannot provide names the project and its
    /// fix, whichever entry asked, with the engine's typed error as its
    /// source; a staging refusal (a linked recipe) is such a failure, and a
    /// cancellation keeps its own typed form.
    #[cfg(unix)] // named projects are Unix-only
    #[tokio::test]
    async fn project_owned_image_failures_name_the_project_on_every_entry() {
        use crate::command::project::agent_launch::image_error;
        use crate::engine::error::EngineError;
        let s = TestSandbox::for_test(TestCase::component("command::commands::workflow_prerequisites::images::contracts::project_owned_image_failures_name_the_project_on_every_entry"));
        let (mut session, engines, runtime) = build_fixture(&s, &[]);
        runtime.images.lock().unwrap().clear();
        let folder = pin_project_owned(&s, &mut session);
        std::fs::create_dir_all(folder.join(".awman")).unwrap();
        std::fs::write(folder.join("Dockerfile.dev"), "FROM scratch\n").unwrap();
        let recipe = folder.join(".awman/Dockerfile.claude");
        std::fs::write(&recipe, format!("FROM {}\n", session.project_image_tag())).unwrap();
        let agent_tag = session.agent_image_tag("claude");
        runtime.fail(&agent_tag, true);
        let mut sink = Frontend::default();
        let unavailable = |error: &CommandError| match error {
            CommandError::ProjectAgentImageUnavailable { source, .. } => Some(match **source {
                EngineError::ImageBuildFailed { .. } => "build",
                EngineError::ImageRecipeUnusable { .. } => "recipe",
                _ => "other",
            }),
            _ => None,
        };

        // A workflow step.
        let error = crate::command::commands::workflow_preflight::ensure_agent_image(
            &engines,
            "claude",
            &session,
            &Default::default(),
            &mut sink,
        )
        .await
        .unwrap_err();
        assert_eq!(unavailable(&error), Some("build"), "{error:?}");
        assert!(
            error.to_string().contains("awman ready --project"),
            "{error}"
        );

        // A launch, through the mapping every launch applies.
        let name = crate::data::session::AgentName::new("claude").unwrap();
        let error = engines
            .agent_engine
            .ensure_available_for_session(
                &session,
                &name,
                &tokio_util::sync::CancellationToken::new(),
                &mut crate::engine::image_prep::MessageSink(&mut sink),
            )
            .await
            .unwrap_err();
        let error = image_error(&session, error);
        assert_eq!(unavailable(&error), Some("build"), "{error:?}");

        // A recipe planted as a link is refused while staging: an image
        // failure too, and nothing is built from it.
        #[cfg(unix)]
        {
            runtime.fail(&agent_tag, false);
            let outside = s.home().join("outside-recipe");
            std::fs::write(&outside, "FROM scratch\nRUN echo secret-marker\n").unwrap();
            std::fs::remove_file(&recipe).unwrap();
            std::os::unix::fs::symlink(&outside, &recipe).unwrap();
            let error = crate::command::commands::workflow_preflight::ensure_agent_image(
                &engines,
                "claude",
                &session,
                &Default::default(),
                &mut sink,
            )
            .await
            .unwrap_err();
            assert_eq!(unavailable(&error), Some("recipe"), "{error:?}");
            assert!(runtime
                .recipes
                .lock()
                .unwrap()
                .iter()
                .all(|recipe| !recipe.contains("secret-marker")));
        }

        // Cancellation is not an image failure.
        let error = image_error(&session, EngineError::ImageAcquisitionCancelled);
        assert_eq!(unavailable(&error), None, "{error:?}");
        assert!(matches!(
            error,
            CommandError::Engine(EngineError::ImageAcquisitionCancelled)
        ));
        s.finish();
    }

    /// Round 6 finding 6: a run whose images are pinned on its session (a
    /// squad directory task's prepared set) is not refreshed or built again
    /// by the workflow command, even when the caller did not mark them
    /// prepared; only the pinned images' CLIs are checked.
    #[tokio::test]
    async fn a_pinned_session_is_never_refreshed_and_only_its_cli_is_checked() {
        let s = TestSandbox::for_test(TestCase::component("command::commands::workflow_prerequisites::images::contracts::a_pinned_session_is_never_refreshed_and_only_its_cli_is_checked"));
        let (mut session, engines, runtime) = build_fixture(&s, &["opencode"]);
        let tag = session.agent_image_tag("opencode");
        session.set_lease_images(crate::data::worker::lease_images::LeaseImageBinding {
            project: session.project_image_tag(),
            agents: [("opencode".to_string(), tag.clone())].into(),
        });
        // The working tree changed after the run pinned its images.
        std::fs::write(
            s.work().join(".awman/Dockerfile.opencode"),
            format!("FROM {}\nRUN echo later\n", session.project_image_tag()),
        )
        .unwrap();
        *runtime.cli_version_line.lock().unwrap() = Some("opencode 1.2.3".into());
        let mut frontend = Frontend {
            interactive: true,
            accept: true,
            ..Default::default()
        };
        let report = prepare_images(
            &engines,
            &session,
            &["opencode".to_string()],
            PrerequisiteOrigin::Static,
            false,
            &mut frontend,
        )
        .await
        .unwrap();
        assert!(report.all_satisfied(), "{report:?}");
        assert!(runtime.built().is_empty(), "a pinned run is never rebuilt");
        assert!(runtime
            .version_probes
            .lock()
            .unwrap()
            .iter()
            .any(|(probed, binary)| *probed == tag && binary == "opencode"));
        // Its image inputs carry the pin: an image it cannot inspect fails
        // closed rather than being kept.
        assert!(
            crate::engine::agent::image_freshness::SessionImageInputs::for_session(&session)
                .unwrap()
                .fails_closed()
        );
        s.finish();
    }
}
