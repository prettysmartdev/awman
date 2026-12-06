//! Init's importing-runtime path shares ready's source selection, local
//! builder, build leases and identity-bound import. The base stays in the
//! source store; only agent images are installed into the runtime.
use super::*;
use crate::engine::agent::AgentRegistry;
use crate::engine::image_prep::{
    AgentImagePreparer, AgentImageRequest, BuildPolicy, ImageBuildContext,
};

/// The result of preparing imported images: the base image (built in the
/// source store) and every agent image, whose failures are all kept.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ImportImageStatus {
    pub base: StepStatus,
    pub agents: StepStatus,
}

impl ImportImageStatus {
    /// The first failure, base image first.
    pub fn failure(&self) -> Option<&str> {
        match (&self.base, &self.agents) {
            (StepStatus::Failed(error), _) | (_, StepStatus::Failed(error)) => Some(error),
            _ => None,
        }
    }
}

impl InitEngine {
    pub(super) async fn rebuild_import_images(
        &mut self,
        frontend: &mut dyn InitFrontend,
    ) -> ImportImageStatus {
        if !self
            .image_preparer
            .as_mut()
            .is_some_and(AgentImagePreparer::can_rebuild_default)
        {
            return ImportImageStatus {
                base: StepStatus::Failed("the Dockerfile audit finished, but images cannot be rebuilt with this source; enable runtime.builtin.builder.enabled and select apple-local or docker-local, or rebuild and import the changed images externally".into()),
                agents: StepStatus::Skipped,
            };
        }
        self.prepare_import_images(true, frontend).await
    }

    pub(crate) fn imports_images(&self) -> bool {
        self.runtime.capabilities().image_acquisition
            == crate::engine::agent_runtime::ImageAcquisition::Import
    }

    fn import_preparer(&self) -> Result<AgentImagePreparer, EngineError> {
        let config = self.session.effective_config();
        let setup = &self.options.setup_root;
        let context = ImageBuildContext {
            git_root: setup.path().to_path_buf(),
            project_dockerfile: self.dockerfile_path.clone(),
            default_agent: self.options.agent.as_str().to_string(),
        };
        let preparer = AgentImagePreparer::new(
            config.builtin_settings()?,
            self.runtime.clone(),
            crate::data::fs::data_paths::data_home(self.session.env())?.into(),
            context,
        )
        .with_default_source_agent(self.session.configured_agent().as_str())
        .with_setup_root(setup.clone())
        .with_definition_env(self.session.env().clone());
        Ok(match &self.options.local_builder {
            Some(builder) => preparer.with_local_builder(builder.clone()),
            None => preparer,
        })
    }

    /// Prepare the audit image, or all trusted project images after the audit
    /// and for `project setup --build`. A fresh pass must rebuild the base
    /// after the audit, but share it between agents in the same source store.
    pub(crate) async fn prepare_import_images(
        &mut self,
        all_agents: bool,
        frontend: &mut dyn InitFrontend,
    ) -> ImportImageStatus {
        if self.image_preparer.is_none() {
            match self.import_preparer() {
                Ok(preparer) => self.image_preparer = Some(preparer),
                Err(error) => {
                    let status = StepStatus::Failed(error.to_string());
                    frontend.report_step_status(&InitStep::BuildAgentImage.into(), status.clone());
                    return ImportImageStatus {
                        base: StepStatus::Skipped,
                        agents: status,
                    };
                }
            }
        }
        let preparer = self.image_preparer.as_mut().expect("initialized above");
        preparer.reset_bases();
        let mut agents = vec![self.options.agent.as_str().to_string()];
        if all_agents {
            let (buildable, skipped) = AgentRegistry::buildable_agent_dockerfiles(
                &self.session,
                self.options
                    .setup_root
                    .dockerfiles(None)
                    .discover_agent_dockerfiles(),
            );
            for skip in skipped {
                frontend.write_message(skip.warning());
            }
            agents.extend(
                buildable
                    .into_iter()
                    .map(|(name, _)| name)
                    .filter(|name| name != self.options.agent.as_str()),
            );
        }
        let mut failures = Vec::new();
        for agent in agents {
            let result = async {
                // Re-resolve trust after an audit may have edited setup files.
                preparer.set_definition(AgentRegistry::resolve_for_session(
                    &self.session,
                    &AgentName::new(&agent)?,
                )?);
                let tag = crate::data::image_tags::setup_agent_image_tag(
                    &self.options.setup_root,
                    &agent,
                );
                preparer
                    .prepare(
                        &AgentImageRequest {
                            tag: &tag,
                            agent: &agent,
                            policy: BuildPolicy::Ready {
                                build: true,
                                no_cache: false,
                                refresh: false,
                            },
                        },
                        frontend,
                    )
                    .await
            }
            .await;
            let error = match result {
                Err(error) => Some(error.to_string()),
                Ok(result) => match (result.build, result.import) {
                    (StepStatus::Failed(error), _) | (_, StepStatus::Failed(error)) => Some(error),
                    (_, StepStatus::Done) => None,
                    (_, status) => Some(format!("image preparation did not complete ({status:?})")),
                },
            };
            if let Some(error) = error {
                let failure = format!("{agent}: {error}");
                frontend.report_step_status(
                    &InitStep::BuildAgentImage.into(),
                    StepStatus::Failed(failure.clone()),
                );
                failures.push(failure);
                // A bootstrap failure must never start the audit with an old image.
                if !all_agents {
                    break;
                }
            }
        }
        let agents = if failures.is_empty() {
            StepStatus::Done
        } else {
            StepStatus::Failed(failures.join("; "))
        };
        let mut base_status = StepStatus::Skipped;
        for result in preparer.take_base_results() {
            if !matches!(base_status, StepStatus::Failed(_)) {
                base_status = result.build;
            }
        }
        ImportImageStatus {
            base: base_status,
            agents,
        }
    }
}
