use super::*;
use crate::engine::image_prep::setup_images::{
    prepare_setup_images, status_text, AgentImageOutcome, SetupImageScope, SetupImageStatus,
    SetupImageSteps, SetupImages,
};
use crate::engine::image_prep::BuildPolicy;

impl ReadyEngine {
    /// Whether the runtime imports prepared images instead of building them.
    fn imports_images(&self) -> bool {
        self.runtime.capabilities().image_acquisition == ImageAcquisition::Import
    }

    /// The invocation's cancel, as an error once it fired.
    fn check_cancelled(&self) -> Result<(), EngineError> {
        self.preparer.cancel_token().check()
    }

    /// The phase after the Dockerfile checks: build or import.
    fn image_phase(&self) -> ReadyPhase {
        if self.imports_images() {
            ReadyPhase::ImportingBaseImage
        } else {
            ReadyPhase::BuildingBaseImage
        }
    }

    pub fn phase(&self) -> &ReadyPhase {
        &self.phase
    }

    pub fn summary(&self) -> ReadySummary {
        self.summary.clone()
    }

    /// Supply command-layer credential health before the terminal summary is
    /// rendered. The ready engine itself never reads credential contents.
    pub fn set_agent_credentials(
        &mut self,
        credentials: Vec<crate::data::ready_summary::AgentCredentialHealth>,
    ) {
        self.summary.agent_credentials = credentials;
    }

    /// The agents to look at beside the selected one: the listed ones, or
    /// without a list every agent with a Dockerfile in the setup root.
    fn agents_to_check(&self, setup_root: &std::path::Path) -> Vec<String> {
        if !self.options.only_agents.is_empty() {
            let listed = self.options.only_agents.iter();
            return listed.map(|agent| agent.as_str().to_string()).collect();
        }
        crate::data::repo_dockerfile_paths::RepoDockerfilePaths::new(setup_root)
            .discover_agent_dockerfiles()
            .into_iter()
            .map(|(name, _)| name)
            .collect()
    }

    /// Whether every agent that this run prepares was asked for, so that a
    /// failed image of any of them makes the run fail.
    fn requires_every_agent(&self) -> bool {
        self.options.image_policy.forces_build() || !self.options.only_agents.is_empty()
    }

    async fn check_local_agents(
        &mut self,
        frontend: &mut dyn ReadyFrontend,
    ) -> Result<(), EngineError> {
        let mut agents =
            self.agents_to_check(crate::engine::image_prep::image_setup_root(&self.session).path());
        agents.push(self.options.agent.as_str().to_string());
        agents.sort();
        agents.dedup();
        self.summary.agent_auth.clear();
        // Collect the whole batch before reporting so transcripts stay together.
        // Each future owns its deadline; slow agents do not delay the others.
        let engine = &*self;
        let checks = agents.into_iter().map(|agent_name| async move {
            // Reuse the selected definition captured before image setup.
            // Other definitions must pass the same trust boundary before
            // their optional host commands can run.
            let definition = if agent_name == engine.options.agent.as_str() {
                engine
                    .definition
                    .clone()
                    .ok_or_else(|| EngineError::Other("selected agent definition missing".into()))
            } else {
                AgentName::new(&agent_name)
                    .map_err(EngineError::from)
                    .and_then(|name| {
                        engine
                            .agent_engine
                            .resolve_definition(&engine.session, &name)
                    })
            };
            let mut ping = None;
            let mut skipped = None;
            let status = match definition {
                Err(error) => StepStatus::Failed(format!("{agent_name}: {error}")),
                Ok(def) if def.ping_argv.is_none() => {
                    skipped = Some(match &def.origin {
                        crate::engine::agent::AgentOrigin::Custom { path, .. } => format!(
                            "no [ping] command in {}; host check skipped",
                            path.display()
                        ),
                        // A host binary could be another major (or start a
                        // shared service); the image is probed instead.
                        crate::engine::agent::AgentOrigin::FirstParty => format!(
                            "{agent_name}: readiness is checked inside the agent image; \
                             host check skipped"
                        ),
                    });
                    StepStatus::Skipped
                }
                Ok(def) => {
                    // Dropping a production ping kills its child. This shorter
                    // ready deadline does not change credential-refresh pings.
                    let result = tokio::time::timeout(
                        std::time::Duration::from_secs(10),
                        engine.host_agent.ping(&def),
                    )
                    .await
                    .unwrap_or(LocalAgentPingResult::TimedOut);
                    let isolated = def.ping_environment
                        == crate::engine::agent::definition::PingEnvironment::AwHostSetup;
                    let status = match &result {
                        LocalAgentPingResult::Ok { .. } => StepStatus::Done,
                        // Containers bring their own copy of the agent.
                        LocalAgentPingResult::Declined(why) => {
                            skipped = Some(format!(
                                "{agent_name}: host check skipped ({why}). This does not affect \
                                 containers."
                            ));
                            StepStatus::Skipped
                        }
                        LocalAgentPingResult::NotInstalled if isolated => {
                            skipped = Some(format!(
                                "{agent_name}: not installed on this machine. This does not \
                                 affect containers."
                            ));
                            StepStatus::Skipped
                        }
                        LocalAgentPingResult::Error { code } if isolated => {
                            let code = code.as_deref().map(|c| format!(" {c}")).unwrap_or_default();
                            StepStatus::Failed(format!(
                                "{agent_name}: error{code} (run {agent_name} on this machine to \
                                 see why)"
                            ))
                        }
                        LocalAgentPingResult::CouldNotRun if isolated => StepStatus::Warn(
                            "aw: host check unavailable (could not validate host setup)".into(),
                        ),
                        LocalAgentPingResult::Error { .. } => {
                            StepStatus::Failed(format!("{agent_name}: error (check auth)"))
                        }
                        LocalAgentPingResult::NotInstalled => {
                            StepStatus::Failed(format!("{agent_name}: not installed"))
                        }
                        LocalAgentPingResult::RefusedInsideCheckout => StepStatus::Failed(format!(
                            "{agent_name}: refused: resolves inside the checkout"
                        )),
                        LocalAgentPingResult::CouldNotRun => {
                            StepStatus::Failed(format!("{agent_name}: could not run"))
                        }
                        LocalAgentPingResult::TimedOut => StepStatus::Warn(format!(
                            "{agent_name}: host ping timed out after 10 seconds"
                        )),
                    };
                    ping = Some(result);
                    status
                }
            };
            (agent_name, status, ping, skipped)
        });
        let results = futures_util::future::join_all(checks).await;
        self.check_cancelled()?;
        for (agent_name, status, ping, skipped) in results {
            use crate::data::message::{MessageLevel, UserMessage};
            if let Some(ping) = ping {
                if matches!(ping, LocalAgentPingResult::Ok { .. }) {
                    frontend.write_message(UserMessage {
                        level: MessageLevel::Info,
                        text: format!("Host auth: {agent_name}"),
                    });
                }
                frontend.report_ping(&ping);
            }
            if let Some(text) = skipped {
                frontend.write_message(UserMessage {
                    level: MessageLevel::Info,
                    text,
                });
            }
            if let StepStatus::Failed(reason) | StepStatus::Warn(reason) = &status {
                frontend.write_message(crate::data::message::UserMessage {
                    level: crate::data::message::MessageLevel::Warning,
                    text: reason.clone(),
                });
            }
            self.summary.agent_auth.push((agent_name, status));
        }
        let failures: Vec<&str> = self
            .summary
            .agent_auth
            .iter()
            .filter_map(|(_, status)| match status {
                StepStatus::Failed(reason) => Some(reason.as_str()),
                _ => None,
            })
            .collect();
        let warnings: Vec<&str> = self
            .summary
            .agent_auth
            .iter()
            .filter_map(|(_, status)| match status {
                StepStatus::Warn(reason) => Some(reason.as_str()),
                _ => None,
            })
            .collect();
        self.summary.local_agent = if !failures.is_empty() {
            StepStatus::Failed(failures.join("; "))
        } else if !warnings.is_empty() {
            StepStatus::Warn(warnings.join("; "))
        } else if self
            .summary
            .agent_auth
            .iter()
            .any(|(_, status)| *status == StepStatus::Done)
        {
            StepStatus::Done
        } else {
            StepStatus::Skipped
        };
        frontend.report_step_status(
            &ReadyStep::CheckLocalAgent.into(),
            self.summary.local_agent.clone(),
        );
        Ok(())
    }

    /// Advance one phase. Drives Q&A and progress through `frontend`.
    pub async fn step(
        &mut self,
        frontend: &mut dyn ReadyFrontend,
    ) -> Result<ReadyPhase, EngineError> {
        use crate::data::templates;

        self.check_cancelled()?;
        // `ready` refuses `--prepare-only --refresh` as invalid usage before
        // an engine exists; an image-only preparation never reaches the
        // host-agent or audit phases whatever its options say.
        frontend.report_phase(&self.phase);
        // Dockerfiles, tags and build contexts come from the session's image
        // setup root: its git root, or its project-owned folder (named after
        // the pinned project identity, never another bound repository).
        let setup = crate::engine::image_prep::image_setup_root(&self.session);
        let git_root = setup.path().to_path_buf();

        // Resolve the agent once, before any phase reads it. An unknown agent fails here, before anything is built or
        // run on the host.
        if self.definition.is_none() {
            let resolved = self
                .agent_engine
                .resolve_definition(&self.session, &self.options.agent);
            let resolved = match resolved {
                Ok(def) => def,
                Err(e) => {
                    if matches!(
                        e,
                        EngineError::AgentDefinitionUntrusted { .. }
                            | EngineError::AgentDefinitionInvalid { .. }
                    ) {
                        self.summary.agent_definition = Some(StepStatus::Failed(e.to_string()));
                        frontend.report_step_status(
                            &ReadyStep::AgentDefinition.into(),
                            StepStatus::Failed(e.to_string()),
                        );
                    }
                    return Err(e);
                }
            };
            for skipped in crate::engine::agent::AgentRegistry::list(
                self.session.env(),
                Some(self.session.definition_root()),
            )
            .skipped
            {
                frontend.write_message(crate::data::message::UserMessage {
                    level: crate::data::message::MessageLevel::Warning,
                    text: format!("{}: {}", skipped.path.display(), skipped.reason),
                });
            }
            if let crate::engine::agent::AgentOrigin::Custom { scope, path, .. } = &resolved.origin
            {
                self.summary.agent_definition = Some(StepStatus::Done);
                frontend.report_step_status(&ReadyStep::AgentDefinition.into(), StepStatus::Done);
                // Resolve succeeded, so a definition that needs approval has it.
                let trust = if crate::engine::agent::AgentRegistry::needs_approval(&resolved) {
                    "trusted ✓"
                } else {
                    "approval not needed"
                };
                frontend.write_message(crate::data::message::UserMessage {
                    level: crate::data::message::MessageLevel::Info,
                    text: format!(
                        "agent definition: loaded from {}:{} — {trust}",
                        scope.as_str(),
                        path.display()
                    ),
                });
            }
            self.preparer.set_definition(resolved.clone());
            self.definition = Some(resolved);
        }

        let next = match &self.phase {
            ReadyPhase::Preflight => {
                // Issue 23: Check aspec folder and work-items config presence.
                // Project-owned setup has neither aspec/ nor .awman/config.json:
                // its settings file is the project folder's config.json.
                // Presence checks never follow a link (a linked entry is
                // present, not followed) and never stat on the executor.
                let present = |path: std::path::PathBuf| async move {
                    tokio::fs::symlink_metadata(path).await.is_ok()
                };
                if setup.is_project_owned() {
                    self.summary.aspec_folder = StepStatus::Skipped;
                } else if present(git_root.join("aspec")).await {
                    self.summary.aspec_folder = StepStatus::Done;
                } else {
                    self.summary.aspec_folder = StepStatus::Warn("aspec/ folder not found".into());
                    frontend.write_message(crate::data::message::UserMessage {
                        level: crate::data::message::MessageLevel::Warning,
                        text: "aspec/ folder not found in git root; run `awman init` to create it."
                            .to_string(),
                    });
                }
                // Repo config: .awman/config.json
                if present(setup.config_path()).await {
                    self.summary.work_items_config = StepStatus::Done;
                } else {
                    self.summary.work_items_config =
                        StepStatus::Warn(".awman/config.json not found".into());
                    frontend.write_message(crate::data::message::UserMessage {
                        level: crate::data::message::MessageLevel::Warning,
                        text: ".awman/config.json not found; run `awman init` to create it."
                            .to_string(),
                    });
                }

                let dockerfile_path = self.preparer.project_dockerfile().to_path_buf();
                // The recipe reader decides whether a link may be used.
                if present(dockerfile_path.clone()).await {
                    self.summary.dockerfile = StepStatus::Done;
                    frontend.report_step_status(
                        &ReadyStep::CheckDockerfile(dockerfile_path.clone()).into(),
                        StepStatus::Done,
                    );
                    self.image_phase()
                } else {
                    ReadyPhase::AwaitingDockerfileDecision
                }
            }
            ReadyPhase::AwaitingDockerfileDecision => {
                let configured_path = self.preparer.project_dockerfile().to_path_buf();
                if frontend.ask_create_dockerfile(&configured_path)? {
                    ReadyPhase::CreatingDockerfile
                } else {
                    ReadyPhase::Failed(ReadyFailure {
                        phase: "AwaitingDockerfileDecision".into(),
                        message: format!("user declined to create {}", configured_path.display()),
                    })
                }
            }
            ReadyPhase::CreatingDockerfile => {
                use crate::data::fs::repo_tree::RepoTree;
                use crate::data::init_files::{
                    create_project_dockerfile, InitFileStatus, ProjectDockerfileTarget,
                };
                let dockerfile_path = self.preparer.project_dockerfile().to_path_buf();
                // The same Layer 0 write `init` uses: never outside the git
                // root, never through a linked ancestor, never over a file
                // that appeared since `Preflight` looked.
                let tree = RepoTree::open(&git_root)?;
                let refused = match ProjectDockerfileTarget::classify(&tree, &dockerfile_path) {
                    ProjectDockerfileTarget::OutsideRepo(path) => {
                        Some(ProjectDockerfileTarget::outside_reason(&path))
                    }
                    ProjectDockerfileTarget::InRepo(rel) => match create_project_dockerfile(
                        &tree,
                        &rel,
                        templates::project_dockerfile_dev().as_bytes(),
                    )? {
                        InitFileStatus::Skipped { reason } => Some(reason),
                        _ => None,
                    },
                };
                if let Some(reason) = refused {
                    return Err(EngineError::Other(format!(
                        "{reason}. Create {} yourself, or point runtime.dockerfile at a path \
                         inside the repository",
                        dockerfile_path.display()
                    )));
                }
                self.summary.dockerfile = StepStatus::Done;
                frontend.report_step_status(
                    &ReadyStep::CreateDockerfile(dockerfile_path.clone()).into(),
                    StepStatus::Done,
                );
                self.image_phase()
            }
            // One shared pass prepares the base and the selected agent's
            // image (and with `--build` every other trusted agent's), built
            // or imported by the runtime; the agent phase then checks the
            // CLI that runs inside the selected image.
            ReadyPhase::BuildingBaseImage | ReadyPhase::ImportingBaseImage => {
                self.prepare_images(&setup, frontend).await;
                if self.imports_images() {
                    ReadyPhase::ImportingAgentImage
                } else {
                    ReadyPhase::BuildingAgentImage
                }
            }
            ReadyPhase::BuildingAgentImage | ReadyPhase::ImportingAgentImage => {
                let tag = self.preparer.agent_tag(self.options.agent.as_str());
                self.verify_agent_cli(frontend, &tag).await;
                ReadyPhase::CheckingNonDefaultAgents
            }
            ReadyPhase::CheckingNonDefaultAgents => {
                let all_agents = self.agents_to_check(&git_root);
                let default_agent = self.options.agent.as_str().to_string();

                let mut missing_agents: Vec<String> = Vec::new();
                let mut missing_images = Vec::new();
                let imports = self.imports_images();
                let mut all_ok = true;
                let mut count = 0usize;
                for agent_name in &all_agents {
                    if *agent_name == default_agent {
                        continue;
                    }
                    count += 1;
                    let other_tag = self.preparer.agent_tag(agent_name);
                    // An image whose build or import failed in this run is
                    // not "done" just because an older one is installed.
                    let failed_now = self
                        .summary
                        .image_results
                        .iter()
                        .any(|r| r.tag == other_tag && r.has_failure());
                    let missing = if failed_now {
                        missing_agents.push(format!("{agent_name} (failed)"));
                        true
                    } else if self.settled.contains(agent_name) {
                        // The image pass prepared it, or reported why not.
                        false
                    } else if let Err(error) = AgentName::new(agent_name)
                        .map_err(EngineError::from)
                        .and_then(|name| self.agent_engine.resolve_definition(&self.session, &name))
                    {
                        let status = StepStatus::Failed(error.to_string());
                        frontend
                            .report_step_status(&(self.agent_step())(agent_name), status.clone());
                        self.summary
                            .non_default_agent_images
                            .push((agent_name.clone(), status));
                        continue;
                    } else {
                        match self.preparer.installed(&other_tag).await {
                            Ok(true) => false,
                            Ok(false) => {
                                missing_agents.push(agent_name.clone());
                                true
                            }
                            // An image the runtime could not confirm is
                            // reported as this agent's failure, never as
                            // missing (which would advise a build) or ready.
                            Err(error) => {
                                let status = StepStatus::Failed(error.to_string());
                                frontend.report_step_status(
                                    &(self.agent_step())(agent_name),
                                    status.clone(),
                                );
                                self.summary
                                    .non_default_agent_images
                                    .push((agent_name.clone(), status));
                                continue;
                            }
                        }
                    };
                    if missing {
                        all_ok = false;
                        // Per image: an importing runtime may import one image,
                        // build another into its source store, and have no
                        // source for a third.
                        let plan = if imports {
                            self.preparer.missing_image_plan(&other_tag, agent_name)
                        } else {
                            crate::data::ready_image::ReadyImagePlan::Build
                        };
                        missing_images.push(crate::data::ready_image::MissingAgentImage {
                            agent: agent_name.clone(),
                            plan,
                        });
                    }
                }

                if self.requires_every_agent() {
                    // `--build` requested every discovered image, and a list
                    // of agents every listed one, so a failed or unfinished
                    // one is a required failure.
                    for result in &mut self.summary.image_results {
                        if result.agent != default_agent {
                            result.optional = false;
                        }
                    }
                }

                if count > 0 {
                    if all_ok {
                        // All non-default agents have valid images → single consolidated row.
                        frontend
                            .report_step_status(&ReadyStep::OtherAgents.into(), StepStatus::Done);
                        self.summary
                            .non_default_agent_images
                            .push(("Other agents".to_string(), StepStatus::Done));
                    } else {
                        // One consolidated "Missing images" row listing the
                        // affected agents — easier to scan than one row per
                        // agent in CLI/TUI/API output.
                        let names_csv = missing_agents.join(", ");
                        let status = StepStatus::Warn(names_csv.clone());
                        frontend
                            .report_step_status(&ReadyStep::MissingImages.into(), status.clone());
                        self.summary
                            .non_default_agent_images
                            .push(("Missing images".to_string(), status));
                        self.summary.missing_images = missing_images;
                        frontend.write_message(crate::data::message::UserMessage {
                            level: crate::data::message::MessageLevel::Warning,
                            text: format!("Missing agent images: {names_csv}"),
                        });
                    }
                }

                if self.options.preparation.checks_authentication() {
                    ReadyPhase::CheckingLocalAgent
                } else {
                    // `--prepare-only`: no host ping, refresh or audit. The
                    // summary records that authentication was not checked.
                    self.skip_authentication_phases(frontend);
                    ReadyPhase::RebuildingAfterAudit
                }
            }
            // SECURITY EXCEPTION: this is the ONE sanctioned host-side agent
            // execution in awman (see `aspec/architecture/security.md`). The
            // first-party ping or the [ping] of an approved custom definition
            // runs on the host with one hardcoded greeting — never
            // user input, repo content, or a working directory — to verify it
            // is installed and authenticated, and to force it to refresh its
            // auth token before credentials are mounted into containerized
            // agents. Do not add other host-side agent invocations.
            ReadyPhase::CheckingLocalAgent => {
                // Defense in depth: this arm is the one host-side agent
                // execution and is unreachable under `ImagesOnly`.
                if !self.options.preparation.checks_authentication() {
                    self.skip_authentication_phases(frontend);
                    self.phase = ReadyPhase::RebuildingAfterAudit;
                    return Ok(self.phase.clone());
                }
                frontend
                    .report_step_status(&ReadyStep::CheckLocalAgent.into(), StepStatus::Running);
                self.check_local_agents(frontend).await?;
                ReadyPhase::RunningAudit
            }
            ReadyPhase::RunningAudit => {
                if !self.options.preparation.checks_authentication() {
                    self.summary.audit = StepStatus::Skipped;
                    self.phase = ReadyPhase::RebuildingAfterAudit;
                    return Ok(self.phase.clone());
                }
                // Issue 7: When --refresh is not set, skip the audit entirely.
                let Some(refresh) = self.options.refresh.clone() else {
                    self.summary.audit = StepStatus::Skipped;
                    self.phase = ReadyPhase::RebuildingAfterAudit;
                    return Ok(self.phase.clone());
                };
                // The audit agent's image failed (the base, the agent image
                // or its CLI): report that typed failure, as init does.
                if let Some(error) = self.image_error.clone() {
                    self.summary.audit = crate::engine::agent::audit::report_launch_failure(
                        frontend,
                        &AuditRunFailure::Launch(error),
                    );
                    self.phase = ReadyPhase::RebuildingAfterAudit;
                    return Ok(self.phase.clone());
                }
                let dockerfile_path = self.preparer.project_dockerfile().to_path_buf();
                // The configured project Dockerfile (`runtime.dockerfile`),
                // read on the blocking pool through the recipe reader builds
                // use (bounded, never through a link out of the root, never
                // opening a FIFO). Only a missing file is not a
                // customisation; an unusable one is not the template.
                let recipes = self.preparer.session_inputs().recipes();
                let read = dockerfile_path.clone();
                let customised = match self.preparer.blocking(move || recipes.read(&read)).await? {
                    Ok(Some(bytes)) => {
                        !templates::dockerfile_matches_template(&String::from_utf8_lossy(&bytes))
                    }
                    Ok(None) => false,
                    Err(error) => {
                        frontend.write_message(crate::data::message::UserMessage {
                            level: crate::data::message::MessageLevel::Warning,
                            text: error.to_string(),
                        });
                        true
                    }
                };
                if customised {
                    frontend.write_message(crate::data::message::UserMessage {
                        level: crate::data::message::MessageLevel::Warning,
                        text: format!(
                            "{} has been customised; audit may overwrite changes.",
                            dockerfile_path.display()
                        ),
                    });
                }
                // --refresh is the explicit request to run the audit. A
                // launch failure (an unscoped Dockerfile included) is
                // reported as init reports it.
                let result = match crate::engine::init::AuditScope::request(
                    refresh.scope.as_ref(),
                    &dockerfile_path,
                    self.session.setup_root().path(),
                ) {
                    Err(error) => Err(AuditRunFailure::Launch(Arc::new(error))),
                    Ok((prompt, workspace_plan)) => {
                        let run_opts = crate::engine::agent::AgentRunOptions {
                            initial_prompt: Some(prompt),
                            workspace_plan,
                            allow_docker: refresh.allow_docker,
                            non_interactive: refresh.non_interactive,
                            ..Default::default()
                        };
                        crate::engine::agent::audit::run(
                            refresh.launcher.as_ref(),
                            &self.runtime,
                            &self.session,
                            &self.options.agent,
                            &run_opts,
                            &self.options.cancel,
                            frontend,
                        )
                        .await
                    }
                };
                self.summary.audit = crate::engine::agent::audit::audit_status(frontend, &result);
                ReadyPhase::RebuildingAfterAudit
            }
            // A successful audit may have edited any setup file: every
            // trusted image is prepared again.
            ReadyPhase::RebuildingAfterAudit => {
                if matches!(self.summary.audit, StepStatus::Done) {
                    self.rebuild_after_audit(&setup, frontend).await;
                } else {
                    self.summary.image_rebuild = StepStatus::Skipped;
                }
                ReadyPhase::Complete
            }
            ReadyPhase::Complete | ReadyPhase::Failed(_) => self.phase.clone(),
        };
        self.phase = next.clone();
        if matches!(self.phase, ReadyPhase::Complete | ReadyPhase::Failed(_)) {
            frontend.report_summary(&self.summary);
        }
        Ok(next)
    }

    /// WI 0157: once the default agent's image is built or imported, execute
    /// its major-specific CLI **inside the image** (on the blocking pool) and
    /// report the version that runs. A wrong major (or no binary) fails
    /// ready; a probe that could not run is a warning, never `Done`. Agents
    /// without a major requirement keep the plain `Done`.
    pub(super) async fn verify_agent_cli(&mut self, frontend: &mut dyn ReadyFrontend, tag: &str) {
        if self.summary.agent_image != StepStatus::Done {
            return;
        }
        let Some(def) = self.definition.clone() else {
            return;
        };
        let Some(status) = self.probe_agent_cli(&def, frontend, tag).await else {
            return;
        };
        if let StepStatus::Failed(message) = &status {
            self.image_error = Some(Arc::new(EngineError::Config(message.clone())));
        }
        self.summary.agent_image = status.clone();
        frontend.report_step_status(&ReadyStep::BuildAgentImage.into(), status);
    }

    /// The CLI inside `def`'s image: `None` when it has no major requirement.
    async fn probe_agent_cli(
        &self,
        def: &crate::engine::agent::ResolvedAgent,
        frontend: &mut dyn ReadyFrontend,
        tag: &str,
    ) -> Option<StepStatus> {
        use crate::data::message::{MessageLevel, UserMessage};
        use crate::engine::container::agent_version::{mismatch_message, CliVersionStatus};
        let requirement = def.cli_version.clone()?;
        let display = def.display_name.clone();
        let agent = def.name.clone();
        let (runtime, probe_tag, pin) =
            (self.runtime.clone(), tag.to_string(), requirement.clone());
        let probed = self
            .preparer
            .blocking(move || runtime.probe_agent_cli_version(&probe_tag, &pin))
            .await
            .unwrap_or_else(|error| CliVersionStatus::Unknown {
                reason: error.to_string(),
            });
        let status = match probed {
            CliVersionStatus::Compatible { version } => {
                frontend.write_message(UserMessage {
                    level: MessageLevel::Info,
                    text: format!("{display} CLI {version} verified inside {tag}"),
                });
                StepStatus::Done
            }
            CliVersionStatus::Mismatch { found, expected } => {
                StepStatus::Failed(mismatch_message(&display, &agent, tag, &found, &expected))
            }
            CliVersionStatus::Unknown { reason } => StepStatus::Warn(format!(
                "could not verify the {} version inside {tag}: {reason}",
                requirement.binary
            )),
        };
        if let StepStatus::Warn(text) | StepStatus::Failed(text) = &status {
            frontend.write_message(UserMessage {
                level: MessageLevel::Warning,
                text: text.clone(),
            });
        }
        Some(status)
    }

    /// Every listed agent must have an image that runs the right CLI. A pass
    /// can end in a warning without one (a source that names only another
    /// agent's image), and the ready phases look inside the selected agent's
    /// image only.
    async fn require_listed_agents(
        &mut self,
        status: &SetupImageStatus,
        frontend: &mut dyn ReadyFrontend,
    ) {
        for (agent, outcome) in &status.agents {
            let AgentImageOutcome::Prepared(prepared) = outcome else {
                continue;
            };
            let tag = self.preparer.agent_tag(agent);
            if let StepStatus::Warn(reason) = prepared {
                if !matches!(self.preparer.installed(&tag).await, Ok(true)) {
                    self.record_requested_image_failure(agent, reason.clone());
                    continue;
                }
            }
            if agent == self.options.agent.as_str() {
                continue;
            }
            let definition = AgentName::new(agent)
                .map_err(EngineError::from)
                .and_then(|name| self.agent_engine.resolve_definition(&self.session, &name));
            let probed = match definition {
                Ok(definition) => self.probe_agent_cli(&definition, frontend, &tag).await,
                Err(error) => Some(StepStatus::Failed(error.to_string())),
            };
            if let Some(StepStatus::Failed(message)) = probed {
                self.record_requested_image_failure(agent, message);
            }
        }
    }

    /// The image phase: the base and the selected agent's image, and with
    /// `--build` every other trusted agent Dockerfile's, through the shared
    /// setup-image pass. `--build` requested every one, so an untrusted or
    /// failed other agent is a required image failure (on the pass's row).
    pub(super) async fn prepare_images(
        &mut self,
        setup: &crate::data::project::SetupRoot,
        frontend: &mut dyn ReadyFrontend,
    ) {
        let policy = self.options.image_policy;
        let scope = if !self.options.only_agents.is_empty() {
            SetupImageScope::Named(self.options.only_agents.clone())
        } else if policy.forces_build() {
            SetupImageScope::All
        } else {
            SetupImageScope::Selected
        };
        let status = self
            .setup_pass(setup, scope, policy, ReadyStep::BuildBaseImage, frontend)
            .await;
        self.settled = status
            .agents
            .iter()
            .map(|(agent, _)| agent.clone())
            .collect();
        if !self.options.only_agents.is_empty() {
            self.require_listed_agents(&status, frontend).await;
        }
        if !self.requires_every_agent() {
            return;
        }
        for (agent, outcome) in status.agents {
            if agent == self.options.agent.as_str() {
                continue;
            }
            let failure = match outcome {
                AgentImageOutcome::Prepared(_) => continue,
                AgentImageOutcome::Failed(error) => status_text(&error),
                AgentImageOutcome::Untrusted(skip) => {
                    let failure = skip.to_string();
                    frontend.report_step_status(
                        &(self.agent_step())(&agent),
                        StepStatus::Failed(failure.clone()),
                    );
                    failure
                }
            };
            self.record_requested_image_failure(&agent, failure);
        }
    }

    /// A successful audit: prepare the base and every trusted agent image
    /// again, each definition resolved again, unless this session cannot
    /// rebuild them (then it warns).
    async fn rebuild_after_audit(
        &mut self,
        setup: &crate::data::project::SetupRoot,
        frontend: &mut dyn ReadyFrontend,
    ) {
        if let Some(warning) = self.preparer.audit_rebuild_unavailable() {
            self.summary.image_rebuild = StepStatus::Warn(warning.to_string());
            return;
        }
        let imports = self.imports_images();
        if imports {
            frontend
                .report_step_status(&ReadyStep::RebuildingAfterAudit.into(), StepStatus::Running);
        }
        let policy = self.options.image_policy.audit_rebuild();
        let status = self
            .setup_pass(
                setup,
                SetupImageScope::All,
                policy,
                ReadyStep::RebuildingAfterAudit,
                frontend,
            )
            .await;
        self.summary.image_rebuild = match status.failure() {
            Some(failure) => StepStatus::Failed(failure),
            None => StepStatus::Done,
        };
        let tag = self.preparer.agent_tag(self.options.agent.as_str());
        self.verify_agent_cli(frontend, &tag).await;
        if imports {
            frontend.report_step_status(
                &ReadyStep::RebuildingAfterAudit.into(),
                self.summary.image_rebuild.clone(),
            );
        }
    }

    /// An agent's row in a setup-image pass on this runtime.
    fn agent_step(&self) -> fn(&str) -> crate::data::setup_step::SetupStep {
        if self.imports_images() {
            |agent| ReadyStep::ImportAgentImageFor(agent.to_string()).into()
        } else {
            |agent| ReadyStep::BuildAgentImageFor(agent.to_string()).into()
        }
    }

    /// Run a setup-image pass with the base reported under `base`, and
    /// record it: its preparation results, the base (a building runtime's;
    /// an importing runtime runs agent images alone) and the selected
    /// agent's image.
    async fn setup_pass(
        &mut self,
        setup: &crate::data::project::SetupRoot,
        scope: SetupImageScope,
        policy: BuildPolicy,
        base: ReadyStep,
        frontend: &mut dyn ReadyFrontend,
    ) -> SetupImageStatus {
        let imports = self.imports_images();
        let selected = if imports {
            ReadyStep::ImportAgentImage
        } else {
            ReadyStep::BuildAgentImage
        };
        let images = SetupImages {
            session: &self.session,
            setup,
            selected: self.options.agent.as_str(),
            scope,
            policy,
            steps: SetupImageSteps {
                base: base.into(),
                selected: selected.into(),
                other: self.agent_step(),
            },
        };
        let status = prepare_setup_images(&mut self.preparer, &images, frontend).await;
        self.summary
            .image_results
            .extend(status.results.iter().cloned());
        self.summary
            .base_image_results
            .extend(status.base_results.iter().cloned());
        self.summary.base_image = if imports {
            StepStatus::Skipped
        } else {
            status.base_status()
        };
        let image = match status.selected(self.options.agent.as_str()) {
            Some(Ok(_)) => {
                self.image_error = None;
                StepStatus::Done
            }
            Some(Err(error)) => {
                let failed = StepStatus::Failed(status_text(&error));
                self.image_error = Some(error);
                failed
            }
            None => return status,
        };
        if imports {
            self.summary.image_source = Some(image.clone());
        }
        self.summary.agent_image = image;
        status
    }

    /// `--build` asked for this discovered agent's image, so its refusal or
    /// build failure is a required image failure, not an optional warning.
    /// Idempotent per tag.
    fn record_requested_image_failure(&mut self, agent: &str, message: String) {
        let tag = self.preparer.agent_tag(agent);
        if self
            .summary
            .image_results
            .iter()
            .any(|r| r.tag == tag && r.has_failure())
        {
            return;
        }
        let mut result = crate::data::ready_image::ReadyImageResult::new(agent, tag.clone());
        result.build = StepStatus::Failed(message);
        result.import = StepStatus::Skipped;
        self.summary.image_results.retain(|r| r.tag != tag);
        self.summary.image_results.push(result);
    }

    /// `ImagesOnly`: record that the host-agent check and the audit did not
    /// run. Neither is a pass; the summary reports authentication as
    /// `not_checked`.
    fn skip_authentication_phases(&mut self, frontend: &mut dyn ReadyFrontend) {
        self.summary.agent_auth.clear();
        self.summary.local_agent = StepStatus::Skipped;
        self.summary.audit = StepStatus::Skipped;
        self.summary.agent_credentials.clear();
        frontend.write_message(crate::data::message::UserMessage {
            level: crate::data::message::MessageLevel::Info,
            text:
                "--prepare-only: host agent checks and audits skipped; authentication not checked"
                    .into(),
        });
    }

    /// Drive to completion: advance phases in a loop until terminal.
    pub async fn run_to_completion(
        &mut self,
        frontend: &mut dyn ReadyFrontend,
    ) -> Result<ReadySummary, EngineError> {
        loop {
            let next = self.step(frontend).await?;
            self.check_cancelled()?;
            if matches!(next, ReadyPhase::Complete | ReadyPhase::Failed(_)) {
                break;
            }
        }
        Ok(self.summary.clone())
    }
}
