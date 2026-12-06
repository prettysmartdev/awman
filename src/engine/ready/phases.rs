use super::*;
use crate::engine::image_prep::setup_images::{
    self, AgentImageOutcome, SetupImageScope, SetupImageStatus, SetupImageSteps, SetupImages,
};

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
        if !self.options.preparation.checks_authentication() && self.options.refresh.is_some() {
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
        let base_tag = crate::data::image_tags::setup_project_image_tag(&setup);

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
            if self.options.refresh.is_some() {
                return Err(EngineError::UnsupportedOnRuntime {
                    runtime: self.runtime.display_name(),
                    operation: "Dockerfile refresh (this runtime uses agent kits)",
                });
            }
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
                &base_tag,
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

                // Rebuild when --build was passed or when the base image is
                // missing. Otherwise skip (`awman ready` is idempotent).
                let needs_build =
                    self.options.build || !self.runtime.image_exists(&base_tag).unwrap_or(false);
                if !needs_build {
                    self.summary.base_image = StepStatus::Done;
                    ReadyPhase::BuildingAgentImage
                } else {
                    frontend
                        .report_step_status(&ReadyStep::BuildBaseImage.into(), StepStatus::Running);
                    let result = async {
                        let request = crate::engine::container::BuildRequest::for_setup_root(
                            &base_tag,
                            self.preparer.project_dockerfile(),
                            &setup,
                            self.options.no_cache,
                        )?;
                        self.preparer
                            .build_runtime_coordinated(request, frontend)
                            .await
                    }
                    .await;
                    self.summary.base_image = match result {
                        Ok(()) => StepStatus::Done,
                        Err(e) => StepStatus::Failed(e.to_string()),
                    };
                    frontend.report_step_status(
                        &ReadyStep::BuildBaseImage.into(),
                        self.summary.base_image.clone(),
                    );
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
                let tag = crate::data::image_tags::setup_agent_image_tag(
                    &setup,
                    self.options.agent.as_str(),
                );
                let sync = crate::engine::agent::provision_agent_dockerfile(
                    self.definition.as_ref().unwrap(),
                    &paths,
                    &base_tag,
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
                let result = async {
                    let request = crate::engine::container::BuildRequest::for_setup_root(
                        &tag,
                        &agent_dockerfile,
                        &setup,
                        self.options.no_cache,
                    )?;
                    self.preparer
                        .build_runtime_coordinated(request, frontend)
                        .await
                }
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
                    self.prepare_other_agent_images(&setup, frontend).await;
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
                            self.record_requested_image_failure(agent_name, error.to_string());
                        }
                        continue;
                    }
                    let other_tag =
                        crate::data::image_tags::setup_agent_image_tag(&setup, agent_name);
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
                // Issue 7: When --refresh is not set, skip the audit entirely.
                let Some(refresh) = self.options.refresh.clone() else {
                    self.summary.audit = StepStatus::Skipped;
                    self.phase = ReadyPhase::RebuildingAfterAudit;
                    return Ok(self.phase.clone());
                };
                if matches!(self.summary.base_image, StepStatus::Failed(_))
                    || matches!(self.summary.agent_image, StepStatus::Failed(_))
                {
                    self.summary.audit = crate::engine::agent::audit::report_launch_failure(
                        frontend,
                        &AuditRunFailure::launch("the audit agent image could not be prepared"),
                    );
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
                            allow_docker: self.options.allow_docker,
                            non_interactive: self.options.non_interactive,
                            env_passthrough: self.options.env_passthrough.clone(),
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
            ReadyPhase::RebuildingAfterAudit => {
                if matches!(self.summary.audit, StepStatus::Done) {
                    let dockerfile_path = self.preparer.project_dockerfile().to_path_buf();
                    let post_hash = dockerfile_hash(&dockerfile_path);
                    let changed = match (self.pre_audit_dockerfile_hash, post_hash) {
                        (Some(pre), Some(post)) => pre != post,
                        // If we can't compute either hash, conservatively assume changed.
                        _ => true,
                    };
                    if changed && self.imports_images() && !self.preparer.can_rebuild_default() {
                        self.summary.image_rebuild = StepStatus::Warn(
                            crate::data::ready_image::ReadyImageWarning::AuditRebuildUnavailable {
                                source_configured: self.preparer.default_image_has_source(),
                            }
                            .to_string(),
                        );
                    } else if changed {
                        self.rebuild_after_audit(&setup, frontend).await;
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
                self.import_default_agent_image(frontend).await;
                // The import counterpart of ENG-1: `--build` also acquires
                // every other agent's image.
                if self.options.build && self.runtime.availability().is_ok() {
                    self.prepare_other_agent_images(&setup, frontend).await;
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
    pub(super) async fn import_default_agent_image(&mut self, frontend: &mut dyn ReadyFrontend) {
        let agent = self.options.agent.as_str().to_string();
        let result = setup_images::prepare_agent_image(
            &mut self.preparer,
            &self.session,
            &agent,
            self.image_policy,
            &mut self.summary.image_results,
            frontend,
        )
        .await;
        self.summary
            .base_image_results
            .extend(self.preparer.take_base_results());
        self.record_default_agent_image(frontend, result);
    }

    /// The default agent's image came out as `result`.
    fn record_default_agent_image(
        &mut self,
        frontend: &mut dyn ReadyFrontend,
        result: Result<StepStatus, String>,
    ) {
        match result {
            Ok(_) => {
                self.summary.agent_image = StepStatus::Done;
                self.summary.image_source = Some(StepStatus::Done);
                let tag = self.preparer.agent_tag(self.options.agent.as_str());
                self.verify_agent_cli(frontend, &tag);
            }
            Err(msg) => self.record_import_failure(msg),
        }
    }

    /// The images of `ready --build`'s other agents (every agent Dockerfile
    /// in the setup root): built on a building runtime, prepared on an
    /// importing one, one row per agent. They are the agents
    /// `CheckingNonDefaultAgents` reports as missing, so the tip it prints
    /// leads here. Every one was requested, so an untrusted or failed one is
    /// a required image failure.
    async fn prepare_other_agent_images(
        &mut self,
        setup: &crate::data::project::SetupRoot,
        frontend: &mut dyn ReadyFrontend,
    ) {
        let policy = self.image_policy;
        let status = self
            .setup_pass(setup, SetupImageScope::Others, policy, frontend)
            .await;
        for (agent, outcome) in status.agents {
            let failure = match outcome {
                AgentImageOutcome::Prepared(_) => continue,
                AgentImageOutcome::Failed(error) => error,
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

    /// A successful audit changed the Dockerfile: prepare the base and every
    /// trusted agent image again, each definition resolved again.
    async fn rebuild_after_audit(
        &mut self,
        setup: &crate::data::project::SetupRoot,
        frontend: &mut dyn ReadyFrontend,
    ) {
        let imports = self.imports_images();
        if imports {
            frontend
                .report_step_status(&ReadyStep::RebuildingAfterAudit.into(), StepStatus::Running);
        }
        let policy = self.image_policy.audit_rebuild();
        let status = self
            .setup_pass(setup, SetupImageScope::All, policy, frontend)
            .await;
        self.summary.image_rebuild = match status.failure() {
            Some(failure) => StepStatus::Failed(failure),
            None => StepStatus::Done,
        };
        if !imports {
            self.summary.base_image = status.base;
            return;
        }
        match status.outcome(self.options.agent.as_str()) {
            Some(AgentImageOutcome::Prepared(prepared)) => {
                self.record_default_agent_image(frontend, Ok(prepared.clone()))
            }
            Some(AgentImageOutcome::Failed(error)) => {
                self.record_default_agent_image(frontend, Err(error.clone()))
            }
            _ => {}
        }
        frontend.report_step_status(
            &ReadyStep::RebuildingAfterAudit.into(),
            self.summary.image_rebuild.clone(),
        );
    }

    /// An agent's row in a setup-image pass on this runtime.
    fn agent_step(&self) -> fn(&str) -> crate::data::setup_step::SetupStep {
        if self.imports_images() {
            |agent| ReadyStep::ImportAgentImageFor(agent.to_string()).into()
        } else {
            |agent| ReadyStep::BuildAgentImageFor(agent.to_string()).into()
        }
    }

    /// Run a setup-image pass and keep its preparation results for the
    /// summary. A base build is reported as the post-audit rebuild.
    async fn setup_pass(
        &mut self,
        setup: &crate::data::project::SetupRoot,
        scope: SetupImageScope,
        policy: crate::engine::image_prep::BuildPolicy,
        frontend: &mut dyn ReadyFrontend,
    ) -> SetupImageStatus {
        let images = SetupImages {
            session: &self.session,
            setup,
            selected: self.options.agent.as_str(),
            scope,
            policy,
            steps: Some(SetupImageSteps {
                base: ReadyStep::RebuildingAfterAudit.into(),
                agent: self.agent_step(),
            }),
        };
        let status =
            setup_images::prepare_setup_images(&mut self.preparer, &images, frontend).await;
        self.summary
            .image_results
            .extend(status.results.iter().cloned());
        self.summary
            .base_image_results
            .extend(status.base_results.iter().cloned());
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
