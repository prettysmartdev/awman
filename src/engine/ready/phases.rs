use super::*;

impl ReadyEngine {
    /// Whether the runtime imports prepared images instead of building them.
    fn imports_images(&self) -> bool {
        self.runtime.capabilities().image_acquisition == ImageAcquisition::Import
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

    async fn check_local_agents(
        &mut self,
        frontend: &mut dyn ReadyFrontend,
    ) -> Result<(), EngineError> {
        let mut agents: Vec<String> = crate::data::repo_dockerfile_paths::RepoDockerfilePaths::new(
            crate::engine::image_prep::image_setup_root(&self.session).path(),
        )
        .discover_agent_dockerfiles()
        .into_iter()
        .map(|(name, _)| name)
        .collect();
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
                    let status = match &result {
                        LocalAgentPingResult::Ok { .. } => StepStatus::Done,
                        LocalAgentPingResult::Error => {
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
        self.cancel.check()?;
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
        use crate::data::repo_dockerfile_paths::RepoDockerfilePaths;
        use crate::data::templates;

        self.cancel.check()?;
        if !self.options.preparation.checks_authentication() && self.options.refresh {
            // `--refresh` runs an agent audit; it cannot join a preparation
            // that promises no agent runs.
            return Err(EngineError::Other(
                "--prepare-only cannot be combined with --refresh (an agent audit)".into(),
            ));
        }
        frontend.report_phase(&self.phase);
        // Dockerfiles, tags and build contexts come from the session's image
        // setup root: its git root, or its project-owned folder (named after
        // the pinned project identity, never another bound repository).
        let setup = crate::engine::image_prep::image_setup_root(&self.session);
        let git_root = setup.path().to_path_buf();
        let project_image_tag =
            |_: &std::path::Path| crate::data::image_tags::setup_project_image_tag(&setup);
        let agent_image_tag = |_: &std::path::Path, agent: &str| {
            crate::data::image_tags::setup_agent_image_tag(&setup, agent)
        };
        let _ = &self.git_engine;
        let _ = &self.overlay_engine;

        // Resolve the agent once, before any phase (the kit branch included)
        // reads it. An unknown agent fails here, before anything is built or
        // run on the host.
        if self.definition.is_none() {
            let resolved = self
                .agent_engine
                .resolve_definition(&self.session, &self.options.agent);
            let resolved = match resolved {
                Ok(def) => def,
                Err(e @ EngineError::CustomAgentRuntimeUnsupported { .. }) => {
                    self.summary.dockerfile = StepStatus::Skipped;
                    self.summary.base_image = StepStatus::Skipped;
                    self.summary.local_agent = StepStatus::Skipped;
                    self.summary.audit = StepStatus::Skipped;
                    self.summary.agent_image = StepStatus::Failed(e.to_string());
                    frontend.report_step_status(
                        &ReadyStep::ApplyAgentKit.into(),
                        self.summary.agent_image.clone(),
                    );
                    self.phase = ReadyPhase::Complete;
                    frontend.report_summary(&self.summary);
                    return Err(e);
                }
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

        // A kit-declarative runtime prepares an agent by emitting and
        // validating a kit, not by building Docker images. The whole
        // container phase machine is skipped in one step. F-40b moved this
        // branch down here from `commands/ready.rs`: it is a paradigm
        // decision, and Layer 1 is where paradigm decisions on
        // `capabilities()` belong.
        if self.runtime.capabilities().kit_declarative
            && !matches!(self.phase, ReadyPhase::Complete)
        {
            let result = self.runtime.ready_agent(
                self.options.agent.as_str(),
                ReadyAgentOptions {
                    no_cache: self.options.no_cache,
                    build: self.options.build,
                },
                frontend,
            );
            // Every container-tier step is genuinely not applicable here, so
            // the summary reports Skipped rather than a misleading Done.
            self.summary.dockerfile = StepStatus::Skipped;
            self.summary.base_image = StepStatus::Skipped;
            self.summary.local_agent = StepStatus::Skipped;
            self.summary.audit = StepStatus::Skipped;
            if !self.options.preparation.checks_authentication() {
                self.summary.agent_credentials.clear();
            }
            self.summary.agent_image = match &result {
                Ok(()) => StepStatus::Done,
                Err(e) => StepStatus::Failed(e.to_string()),
            };
            frontend.report_step_status(
                &ReadyStep::ApplyAgentKit.into(),
                self.summary.agent_image.clone(),
            );
            self.phase = ReadyPhase::Complete;
            frontend.report_summary(&self.summary);
            result?;
            return Ok(self.phase.clone());
        }

        if self.phase == ReadyPhase::BuildingBaseImage
            && self.image_policy == crate::engine::image_prep::BuildPolicy::SessionSetup
            && self.runtime.capabilities().image_acquisition == ImageAcquisition::Build
            && self.session.lease_images().is_none()
        {
            let paths = RepoDockerfilePaths::new(&git_root);
            crate::engine::agent::provision_agent_dockerfile(
                self.definition.as_ref().unwrap(),
                &paths,
                &project_image_tag(&git_root),
            )
            .await?;
            let inputs = crate::engine::agent::image_freshness::SessionImageInputs::for_setup_root(
                &setup,
                &self.session.effective_config(),
            )?;
            crate::engine::agent::image_freshness::refresh_stale_images(
                self.runtime.clone(),
                &inputs,
                &[self.options.agent.to_string()],
                frontend,
            )
            .await?;
        }

        let next = match &self.phase {
            ReadyPhase::Preflight => {
                // Issue 23: Check aspec folder and work-items config presence.
                // Project-owned setup has neither aspec/ nor .awman/config.json:
                // its settings file is the project folder's config.json.
                let aspec_dir = git_root.join("aspec");
                if setup.is_project_owned() {
                    self.summary.aspec_folder = StepStatus::Skipped;
                } else if aspec_dir.exists() {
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
                let repo_config = setup.config_path();
                if repo_config.exists() {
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
                if dockerfile_path.exists() {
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
                let tree =
                    RepoTree::open(&git_root).map_err(|e| EngineError::Other(e.to_string()))?;
                let refused = match ProjectDockerfileTarget::classify(&tree, &dockerfile_path) {
                    ProjectDockerfileTarget::OutsideRepo(path) => {
                        Some(ProjectDockerfileTarget::outside_reason(&path))
                    }
                    ProjectDockerfileTarget::InRepo(rel) => match create_project_dockerfile(
                        &tree,
                        &rel,
                        templates::project_dockerfile_dev().as_bytes(),
                    )
                    .map_err(|e| EngineError::Other(e.to_string()))?
                    {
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
            ReadyPhase::BuildingBaseImage => {
                // Issue 22: Docker daemon pre-check — soft failure allows
                // run_to_completion to surface a summary rather than aborting.
                if !self.runtime.is_available() {
                    let runtime = self.runtime.display_name();
                    let msg = format!(
                        "{runtime} is not available. Ensure {runtime} is running and retry."
                    );
                    self.summary.base_image = StepStatus::Failed(msg.clone());
                    frontend.report_step_status(
                        &ReadyStep::BuildBaseImage.into(),
                        StepStatus::Failed(msg),
                    );
                    // Bypass the `self.phase = next` assignment below to short-
                    // circuit straight to the next phase, but DO advance self.phase
                    // first — otherwise `run_to_completion` re-enters this branch
                    // forever (the docker-unavailable case is otherwise infinite).
                    self.phase = ReadyPhase::BuildingAgentImage;
                    return Ok(self.phase.clone());
                }

                let tag = project_image_tag(&git_root);
                // Rebuild when --build was passed or when the base image is
                // missing. Otherwise skip (`awman ready` is idempotent).
                let needs_build =
                    self.options.build || !self.runtime.image_exists(&tag).unwrap_or(false);
                if !needs_build {
                    self.summary.base_image = StepStatus::Done;
                    ReadyPhase::BuildingAgentImage
                } else {
                    frontend
                        .report_step_status(&ReadyStep::BuildBaseImage.into(), StepStatus::Running);
                    let dockerfile_path = self.preparer.project_dockerfile().to_path_buf();
                    let result = self
                        .coordinated_build(
                            setup_build_request(
                                &setup,
                                &tag,
                                &dockerfile_path,
                                &git_root,
                                self.options.no_cache,
                            ),
                            frontend,
                        )
                        .await;
                    match result {
                        Ok(()) => {
                            self.summary.base_image = StepStatus::Done;
                            frontend.report_step_status(
                                &ReadyStep::BuildBaseImage.into(),
                                StepStatus::Done,
                            );
                        }
                        Err(e) => {
                            let msg = e.to_string();
                            self.summary.base_image = StepStatus::Failed(msg.clone());
                            frontend.report_step_status(
                                &ReadyStep::BuildBaseImage.into(),
                                StepStatus::Failed(msg),
                            );
                        }
                    }
                    ReadyPhase::BuildingAgentImage
                }
            }
            ReadyPhase::BuildingAgentImage => {
                // Issue 22 (extended for WI 0078): if Docker isn't available
                // there's no point attempting to download an agent Dockerfile
                // from the network — the build would fail anyway. Mark as
                // failed and continue, so the setup task exits promptly in
                // sandboxed test environments.
                if !self.runtime.is_available() {
                    let msg = format!("{} is not available.", self.runtime.display_name());
                    self.summary.agent_image = StepStatus::Failed(msg.clone());
                    frontend.report_step_status(
                        &ReadyStep::BuildAgentImage.into(),
                        StepStatus::Failed(msg),
                    );
                    return Ok({
                        self.phase = ReadyPhase::CheckingNonDefaultAgents;
                        self.phase.clone()
                    });
                }
                let paths = RepoDockerfilePaths::new(&git_root);
                let agent_dockerfile = paths.agent_dockerfile(self.options.agent.as_str());
                let tag = agent_image_tag(&git_root, self.options.agent.as_str());
                let sync = crate::engine::agent::provision_agent_dockerfile(
                    self.definition.as_ref().unwrap(),
                    &paths,
                    &project_image_tag(&git_root),
                )
                .await?;
                for warning in &sync.warnings {
                    frontend.write_message(crate::data::message::UserMessage {
                        level: crate::data::message::MessageLevel::Warning,
                        text: warning.clone(),
                    });
                }
                let needs_build = self.options.build
                    || (self.definition.as_ref().unwrap().is_custom()
                        && sync == crate::engine::agent::DockerfileSync::Written)
                    || !self.runtime.image_exists(&tag).unwrap_or(false);
                if !needs_build {
                    self.summary.agent_image = StepStatus::Done;
                    self.verify_agent_cli(frontend, &tag);
                    return Ok({
                        self.phase = ReadyPhase::CheckingNonDefaultAgents;
                        self.phase.clone()
                    });
                }
                frontend
                    .report_step_status(&ReadyStep::BuildAgentImage.into(), StepStatus::Running);
                let result = self
                    .coordinated_build(
                        setup_build_request(
                            &setup,
                            &tag,
                            &agent_dockerfile,
                            &git_root,
                            self.options.no_cache,
                        ),
                        frontend,
                    )
                    .await;
                match result {
                    Ok(()) => {
                        self.summary.agent_image = StepStatus::Done;
                        frontend.report_step_status(
                            &ReadyStep::BuildAgentImage.into(),
                            StepStatus::Done,
                        );
                        self.verify_agent_cli(frontend, &tag);
                    }
                    Err(e) => {
                        let message = crate::engine::agent::custom_build_failure(
                            self.definition.as_ref().unwrap(),
                            &e,
                        );
                        self.summary.agent_image = StepStatus::Failed(message.clone());
                        frontend.report_step_status(
                            &ReadyStep::BuildAgentImage.into(),
                            StepStatus::Failed(message),
                        );
                    }
                }

                // ENG-1: When --build is set, also build all other agent images.
                if self.options.build {
                    let all_agents = paths.discover_agent_dockerfiles();
                    let default_agent = self.options.agent.as_str().to_string();
                    for (agent_name, agent_path) in &all_agents {
                        if *agent_name == default_agent {
                            continue;
                        }
                        let provision = async {
                            let name = AgentName::new(agent_name)?;
                            let def = self.agent_engine.resolve_definition(&self.session, &name)?;
                            let sync = crate::engine::agent::provision_agent_dockerfile(
                                &def,
                                &paths,
                                &project_image_tag(&git_root),
                            )
                            .await?;
                            Ok::<_, EngineError>((def, sync))
                        }
                        .await;
                        let (definition, sync) = match provision {
                            Ok(result) => result,
                            Err(error) => {
                                frontend.report_step_status(
                                    &ReadyStep::BuildAgentImageFor(agent_name.clone()).into(),
                                    StepStatus::Failed(error.to_string()),
                                );
                                self.record_requested_image_failure(
                                    &git_root,
                                    agent_name,
                                    error.to_string(),
                                );
                                continue;
                            }
                        };
                        for warning in sync.warnings {
                            frontend.write_message(crate::data::message::UserMessage {
                                level: crate::data::message::MessageLevel::Warning,
                                text: warning,
                            });
                        }
                        let other_tag = agent_image_tag(&git_root, agent_name);
                        frontend.report_step_status(
                            &ReadyStep::BuildAgentImageFor(agent_name.to_string()).into(),
                            StepStatus::Running,
                        );
                        let agent_result = self
                            .coordinated_build(
                                setup_build_request(
                                    &setup,
                                    &other_tag,
                                    agent_path,
                                    &git_root,
                                    self.options.no_cache,
                                ),
                                frontend,
                            )
                            .await;
                        match agent_result {
                            Ok(()) => {
                                frontend.report_step_status(
                                    &ReadyStep::BuildAgentImageFor(agent_name.to_string()).into(),
                                    StepStatus::Done,
                                );
                            }
                            Err(e) => {
                                let message =
                                    crate::engine::agent::custom_build_failure(&definition, e);
                                frontend.report_step_status(
                                    &ReadyStep::BuildAgentImageFor(agent_name.to_string()).into(),
                                    StepStatus::Failed(message.clone()),
                                );
                                self.record_requested_image_failure(&git_root, agent_name, message);
                            }
                        }
                    }
                }

                ReadyPhase::CheckingNonDefaultAgents
            }
            ReadyPhase::CheckingNonDefaultAgents => {
                let paths = RepoDockerfilePaths::new(&git_root);
                let all_agents = paths.discover_agent_dockerfiles();
                let default_agent = self.options.agent.as_str().to_string();

                let mut missing_agents: Vec<(String, String)> = Vec::new();
                let mut missing_images = Vec::new();
                let imports = self.imports_images();
                let mut all_ok = true;
                let mut count = 0usize;
                for (agent_name, _agent_path) in &all_agents {
                    if *agent_name == default_agent {
                        continue;
                    }
                    count += 1;
                    let name = AgentName::new(agent_name)?;
                    if let Err(error) = self.agent_engine.resolve_definition(&self.session, &name) {
                        let status = StepStatus::Failed(error.to_string());
                        frontend.report_step_status(
                            &ReadyStep::BuildAgentImageFor(agent_name.clone()).into(),
                            status.clone(),
                        );
                        self.summary
                            .non_default_agent_images
                            .push((agent_name.clone(), status));
                        if self.options.build {
                            self.record_requested_image_failure(
                                &git_root,
                                agent_name,
                                error.to_string(),
                            );
                        }
                        continue;
                    }
                    let other_tag = agent_image_tag(&git_root, agent_name);
                    // An image whose build or import failed in this run is
                    // not "done" just because an older one is installed.
                    let failed_now = self
                        .summary
                        .image_results
                        .iter()
                        .any(|r| r.tag == other_tag && r.has_failure());
                    let missing = if failed_now {
                        missing_agents.push((format!("{agent_name} (failed)"), other_tag.clone()));
                        true
                    } else if !self.runtime.image_exists(&other_tag).unwrap_or(false) {
                        missing_agents.push((agent_name.clone(), other_tag.clone()));
                        true
                    } else {
                        false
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

                if self.options.build {
                    // `--build` requested every discovered image, so a
                    // failed or unfinished one is a required failure.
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
                        let names_csv = missing_agents
                            .iter()
                            .map(|(n, _)| n.as_str())
                            .collect::<Vec<_>>()
                            .join(", ");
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
                let dockerfile_path = self.preparer.project_dockerfile().to_path_buf();
                self.pre_audit_dockerfile_hash = dockerfile_hash(&dockerfile_path);
                ReadyPhase::RunningAudit
            }
            ReadyPhase::RunningAudit => {
                if !self.options.preparation.checks_authentication() {
                    self.summary.audit = StepStatus::Skipped;
                    self.phase = ReadyPhase::RebuildingAfterAudit;
                    return Ok(self.phase.clone());
                }
                // A named project's refresh audit must see every bound repository
                // and the project setup mount; that is `project setup --audit`,
                // never this single-repository audit.
                if self.options.refresh && self.session.project_membership().is_some() {
                    let reason = "ready --refresh does not audit a named project; run \
                                  `awman project setup --audit` in the project"
                        .to_string();
                    frontend.write_message(crate::data::message::UserMessage {
                        level: crate::data::message::MessageLevel::Warning,
                        text: reason.clone(),
                    });
                    self.summary.audit = StepStatus::Failed(reason);
                    self.phase = ReadyPhase::RebuildingAfterAudit;
                    return Ok(self.phase.clone());
                }
                // Issue 7: When --refresh is not set, skip the audit entirely.
                if !self.options.refresh {
                    self.summary.audit = StepStatus::Skipped;
                    self.phase = ReadyPhase::RebuildingAfterAudit;
                    return Ok(self.phase.clone());
                }
                let dockerfile_path = self.preparer.project_dockerfile().to_path_buf();
                if dockerfile_path.exists() {
                    let content = std::fs::read_to_string(&dockerfile_path).unwrap_or_default();
                    if !templates::dockerfile_matches_template(&content) {
                        frontend.write_message(crate::data::message::UserMessage {
                            level: crate::data::message::MessageLevel::Warning,
                            text:
                                "Dockerfile.dev has been customised; audit may overwrite changes."
                                    .into(),
                        });
                    }
                }
                if frontend.ask_run_audit_on_template()? {
                    use crate::data::templates::ready_audit_prompt;
                    use crate::engine::agent::AgentRunOptions;

                    let run_opts = AgentRunOptions {
                        yolo: None,
                        auto: None,
                        plan: None,
                        allowed_tools: vec![],
                        disallowed_tools: vec![],
                        initial_prompt: Some(ready_audit_prompt().to_string()),
                        allow_docker: self.options.allow_docker,
                        non_interactive: self.options.non_interactive,
                        model: None,
                        env_passthrough: self.options.env_passthrough.clone(),
                        directory_overlays: vec![],
                        include_all_skills: false,
                        named_skills: vec![],
                        image_tag_override: None,
                        ..Default::default()
                    };
                    match self.agent_engine.build_options(
                        &self.session,
                        &self.options.agent,
                        &run_opts,
                    ) {
                        Err(e) => {
                            self.summary.audit = StepStatus::Failed(e.to_string());
                        }
                        Ok(options) => match ResolvedAgentOptions::container(options)
                            .and_then(|o| self.runtime.build(o))
                        {
                            Err(e) => {
                                self.summary.audit = StepStatus::Failed(e.to_string());
                            }
                            Ok(instance) => {
                                let container_fe = frontend.container_frontend();
                                match instance.run_with_frontend(container_fe) {
                                    Err(e) => {
                                        self.summary.audit = StepStatus::Failed(e.to_string());
                                    }
                                    Ok(mut exec) => match exec.wait().await {
                                        Err(e) => {
                                            self.summary.audit = StepStatus::Failed(e.to_string());
                                        }
                                        Ok(exit) => {
                                            if exit.exit_code == 0 {
                                                self.summary.audit = StepStatus::Done;
                                            } else {
                                                self.summary.audit = StepStatus::Failed(format!(
                                                    "audit exited with code {}",
                                                    exit.exit_code
                                                ));
                                            }
                                        }
                                    },
                                }
                            }
                        },
                    }
                } else {
                    self.summary.audit = StepStatus::Skipped;
                }
                ReadyPhase::RebuildingAfterAudit
            }
            ReadyPhase::RebuildingAfterAudit => {
                if matches!(self.summary.audit, StepStatus::Done) {
                    let dockerfile_path = self.preparer.project_dockerfile().to_path_buf();
                    let post_hash = dockerfile_hash(&dockerfile_path);
                    let changed = match (self.pre_audit_dockerfile_hash, post_hash) {
                        (Some(pre), Some(post)) => pre != post,
                        // If we can't compute either hash, conservatively assume changed.
                        _ => true,
                    };
                    if changed && self.imports_images() && self.preparer.can_rebuild_default() {
                        frontend.report_step_status(
                            &ReadyStep::RebuildingAfterAudit.into(),
                            StepStatus::Running,
                        );
                        let old_build = self.options.build;
                        self.options.build = true;
                        let old_policy = self.image_policy;
                        self.image_policy = old_policy.audit_rebuild();
                        self.preparer.reset_bases();
                        self.preparer.prevalidate_build_targets(self.image_policy);
                        let prior = self.summary.image_results.len();
                        self.import_default_agent_image(frontend, &git_root).await;
                        self.import_other_agent_images(frontend, &git_root).await;
                        self.options.build = old_build;
                        self.image_policy = old_policy;
                        let failure = self.summary.image_results[prior..]
                            .iter()
                            .find(|r| r.has_failure())
                            .map(|r| format!("audit rebuild of {} failed", r.tag))
                            .or_else(|| match &self.summary.agent_image {
                                StepStatus::Failed(message) => {
                                    Some(format!("audit rebuild failed: {message}"))
                                }
                                _ => None,
                            });
                        self.summary.image_rebuild = match failure {
                            Some(message) => StepStatus::Failed(message),
                            None => StepStatus::Done,
                        };
                        frontend.report_step_status(
                            &ReadyStep::RebuildingAfterAudit.into(),
                            self.summary.image_rebuild.clone(),
                        );
                    } else if changed && self.imports_images() {
                        self.summary.image_rebuild = StepStatus::Warn(
                            crate::data::ready_image::ReadyImageWarning::AuditRebuildUnavailable {
                                source_configured: self.preparer.default_image_has_source(),
                            }
                            .to_string(),
                        );
                    } else if changed {
                        frontend.report_step_status(
                            &ReadyStep::RebuildingAfterAudit.into(),
                            StepStatus::Running,
                        );
                        let tag = project_image_tag(&git_root);
                        let dockerfile_path_clone = dockerfile_path.clone();
                        let mut sink = |line: &str| {
                            frontend
                                .report_step_status(&SetupStep::output(line), StepStatus::Running);
                        };
                        let result = self.runtime.build_image(
                            &setup_build_request(
                                &setup,
                                &tag,
                                &dockerfile_path_clone,
                                &git_root,
                                self.options.no_cache,
                            ),
                            &mut sink,
                        );
                        match result {
                            Ok(()) => {
                                self.summary.base_image = StepStatus::Done;
                                self.summary.image_rebuild = StepStatus::Done;
                                frontend.report_step_status(
                                    &ReadyStep::RebuildingAfterAudit.into(),
                                    StepStatus::Done,
                                );
                            }
                            Err(e) => {
                                let msg = e.to_string();
                                self.summary.base_image = StepStatus::Failed(msg.clone());
                                self.summary.image_rebuild = StepStatus::Failed(msg.clone());
                                frontend.report_step_status(
                                    &ReadyStep::RebuildingAfterAudit.into(),
                                    StepStatus::Failed(msg),
                                );
                            }
                        }

                        // Issue 9: Also rebuild agent images that layer FROM the project base.
                        let awman_dir = git_root.join(".awman");
                        if awman_dir.exists() {
                            if let Ok(entries) = std::fs::read_dir(&awman_dir) {
                                for entry in entries.flatten() {
                                    let name = entry.file_name();
                                    let name_str = name.to_string_lossy().to_string();
                                    if name_str.starts_with("Dockerfile.") {
                                        let agent =
                                            name_str.strip_prefix("Dockerfile.").unwrap_or("");
                                        if !agent.is_empty() {
                                            let prepared = async {
                                                let name = AgentName::new(agent)?;
                                                let def = if agent == self.options.agent.as_str() {
                                                    self.definition.clone().expect("ready resolved the selected definition")
                                                } else {
                                                    self.agent_engine.resolve_definition(&self.session, &name)?
                                                };
                                                let sync = crate::engine::agent::provision_agent_dockerfile(
                                                    &def, &crate::data::RepoDockerfilePaths::new(&git_root), &tag,
                                                ).await?;
                                                Ok::<_, EngineError>((def, sync))
                                            }.await;
                                            let (definition, sync) = match prepared {
                                                Ok(prepared) => prepared,
                                                Err(error) => {
                                                    frontend.report_step_status(
                                                        &ReadyStep::BuildAgentImageFor(
                                                            agent.into(),
                                                        )
                                                        .into(),
                                                        StepStatus::Failed(error.to_string()),
                                                    );
                                                    continue;
                                                }
                                            };
                                            for warning in sync.warnings {
                                                frontend.write_message(crate::data::message::UserMessage {
                                                    level: crate::data::message::MessageLevel::Warning, text: warning,
                                                });
                                            }
                                            let agent_tag = agent_image_tag(&git_root, agent);
                                            let mut agent_sink = |line: &str| {
                                                frontend.report_step_status(
                                                    &SetupStep::output(line),
                                                    StepStatus::Running,
                                                );
                                            };
                                            let result = self.runtime.build_image(
                                                &setup_build_request(
                                                    &setup,
                                                    &agent_tag,
                                                    &entry.path(),
                                                    &git_root,
                                                    self.options.no_cache,
                                                ),
                                                &mut agent_sink,
                                            );
                                            if let Err(error) = result {
                                                frontend.report_step_status(
                                                    &ReadyStep::BuildAgentImageFor(agent.into())
                                                        .into(),
                                                    StepStatus::Failed(
                                                        crate::engine::agent::custom_build_failure(
                                                            &definition,
                                                            error,
                                                        ),
                                                    ),
                                                );
                                            }
                                        }
                                    }
                                }
                            }
                        }
                    } else {
                        self.summary.image_rebuild = StepStatus::Skipped;
                    }
                } else {
                    self.summary.image_rebuild = StepStatus::Skipped;
                }
                ReadyPhase::Complete
            }
            // Import-acquisition phases (`ImageAcquisition::Import`). The
            // opted-in local builder prepares images in their source stores;
            // execution remains in the importing runtime.
            //
            // The project image (`Dockerfile.dev`) is only a build input for
            // the agent images; an importing runtime runs agent images alone,
            // so there is nothing to import for it.
            ReadyPhase::ImportingBaseImage => {
                self.summary.base_image = StepStatus::Skipped;
                ReadyPhase::ImportingAgentImage
            }
            ReadyPhase::ImportingAgentImage => {
                self.preparer.prevalidate_build_targets(self.image_policy);
                self.import_default_agent_image(frontend, &git_root).await;
                // The import counterpart of ENG-1: `--build` also acquires
                // every other agent's image.
                if self.options.build && self.runtime.availability().is_ok() {
                    self.import_other_agent_images(frontend, &git_root).await;
                }
                ReadyPhase::CheckingNonDefaultAgents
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
    /// its major-specific CLI **inside the image** and report the version that runs.
    /// A wrong major (or no binary) fails ready; a probe that could not run is
    /// a warning, never `Done`. Agents without a major requirement
    /// keep the plain `Done`.
    pub(super) fn verify_agent_cli(&mut self, frontend: &mut dyn ReadyFrontend, tag: &str) {
        use crate::data::message::{MessageLevel, UserMessage};
        use crate::engine::container::agent_version::{mismatch_message, CliVersionStatus};
        if self.summary.agent_image != StepStatus::Done {
            return;
        }
        let Some(def) = self.definition.as_ref() else {
            return;
        };
        let Some(requirement) = def.cli_version.clone() else {
            return;
        };
        let display = def.display_name.clone();
        let agent = def.name.clone();
        let status = match self.runtime.probe_agent_cli_version(tag, &requirement) {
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
        self.summary.agent_image = status.clone();
        frontend.report_step_status(&ReadyStep::BuildAgentImage.into(), status);
    }

    /// `ImportingAgentImage`: import the default agent's image and record the
    /// outcome in the summary.
    pub(super) async fn import_default_agent_image(
        &mut self,
        frontend: &mut dyn ReadyFrontend,
        git_root: &std::path::Path,
    ) {
        let agent = self.options.agent.as_str().to_string();
        match self.prepare_agent_image(frontend, git_root, &agent).await {
            Ok(_) => {
                self.summary.agent_image = StepStatus::Done;
                self.summary.image_source = Some(StepStatus::Done);
                let tag = self.preparer.agent_tag(&agent);
                self.verify_agent_cli(frontend, &tag);
            }
            Err(msg) => self.record_import_failure(msg),
        }
    }

    pub(super) async fn prepare_agent_image(
        &mut self,
        frontend: &mut dyn ReadyFrontend,
        // Tags come from the preparer's setup root; kept for call-site symmetry.
        _image_root: &std::path::Path,
        agent: &str,
    ) -> Result<StepStatus, String> {
        let tag = self.preparer.agent_tag(agent);
        // Decided from configuration alone, before the source is contacted:
        // only an image with no usable source gets the missing-source text.
        let missing = self.missing_source_message(&tag, agent);
        let prepared = self
            .preparer
            .prepare(
                &crate::engine::image_prep::AgentImageRequest {
                    tag: &tag,
                    agent,
                    policy: self.image_policy,
                },
                frontend,
            )
            .await;
        let mut result = match (prepared, &missing) {
            (Ok(result), _) => result,
            (Err(EngineError::ImageSourceUnconfigured { .. }), Some(message)) => {
                return Err(message.clone())
            }
            (Err(e), _) => return Err(crate::engine::oci::docker_engine::failure_message(&e)),
        };
        if let Some(message) = &missing {
            // Keep the status variant (a kept installed image stays `Done`,
            // a pinned-default warning stays `Warn`); only a failure's text
            // becomes the one-line, config-naming explanation.
            for status in [&mut result.build, &mut result.import] {
                if let StepStatus::Failed(text) = status {
                    *text = message.clone();
                }
            }
        }
        self.summary
            .base_image_results
            .extend(self.preparer.take_base_results());
        let error = [&result.build, &result.import]
            .into_iter()
            .find_map(|status| match status {
                StepStatus::Failed(text) => Some(text.clone()),
                _ => None,
            });
        let status = result.import.clone();
        if !matches!(status, StepStatus::Warn(_)) && result.source_kind.is_some()
            || result.has_failure()
        {
            self.summary.image_results.push(result);
        }
        match error {
            Some(error) => Err(error),
            None => Ok(status),
        }
    }
    /// The one-line missing-source explanation for `tag`, when the runtime
    /// imports images and configuration gives `tag` no usable source. It
    /// names the tag, the config keys and files that fix it, and the
    /// accepted values; `None` for a configured source, however it fails.
    fn missing_source_message(&self, tag: &str, agent: &str) -> Option<String> {
        if !self.imports_images() {
            return None;
        }
        crate::data::config::image_source_setup::missing_image_source_guidance(
            &self.session,
            tag,
            agent,
            agent == self.session.configured_agent().as_str(),
        )
    }

    /// `ready --build` on an importing runtime: acquire every non-default
    /// agent's image too, one row per agent. The agents are the ones with a
    /// `.awman/Dockerfile.<agent>` — the same set `CheckingNonDefaultAgents`
    /// reports as missing — so the tip it prints leads here.
    async fn import_other_agent_images(
        &mut self,
        frontend: &mut dyn ReadyFrontend,
        git_root: &std::path::Path,
    ) {
        use crate::data::repo_dockerfile_paths::RepoDockerfilePaths;

        let default_agent = self.options.agent.as_str().to_string();
        let others = RepoDockerfilePaths::new(git_root).discover_agent_dockerfiles();
        for (agent, _) in &others {
            if *agent == default_agent {
                continue;
            }
            if self.cancel.check().is_err() {
                return;
            }
            let status = match self.prepare_agent_image(frontend, git_root, agent).await {
                Ok(status) => status,
                Err(msg) => StepStatus::Failed(msg),
            };
            // The preparer owns progress. Keep early refusals visible without
            // wrapping successful preparation in a second import row.
            if matches!(status, StepStatus::Failed(_) | StepStatus::Warn(_)) {
                frontend.report_step_status(
                    &ReadyStep::ImportAgentImageFor(agent.clone()).into(),
                    status,
                );
            }
        }
    }

    /// `--build` asked for this discovered agent's image, so its refusal or
    /// build failure is a required image failure, not an optional warning.
    /// Idempotent per tag.
    fn record_requested_image_failure(
        &mut self,
        _image_root: &std::path::Path,
        agent: &str,
        message: String,
    ) {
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

    fn record_import_failure(&mut self, msg: String) {
        self.summary.agent_image = StepStatus::Failed(msg.clone());
        self.summary.image_source = Some(StepStatus::Failed(msg));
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
            self.cancel.check()?;
            if matches!(next, ReadyPhase::Complete | ReadyPhase::Failed(_)) {
                break;
            }
        }
        Ok(self.summary.clone())
    }
}

/// Compute a simple hash of a file's contents for change detection.
/// Returns `None` when the file cannot be read.
fn dockerfile_hash(path: &std::path::Path) -> Option<u64> {
    use std::hash::{Hash, Hasher};
    let contents = std::fs::read(path).ok()?;
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    contents.hash(&mut hasher);
    Some(hasher.finish())
}

/// A runtime build request for `setup`'s image family. A project-owned root
/// carries its typed identity, so tags/labels follow the pinned project and
/// the backend asserts the context is exactly the project folder.
fn setup_build_request(
    setup: &crate::data::project::SetupRoot,
    tag: &str,
    dockerfile: &std::path::Path,
    context: &std::path::Path,
    no_cache: bool,
) -> crate::engine::container::BuildRequest {
    let mut request =
        crate::engine::container::BuildRequest::runtime(tag, dockerfile, context, no_cache);
    if setup.is_project_owned() {
        request.setup_root = Some(setup.clone());
    }
    request
}
