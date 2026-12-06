//! Init's images: the audit bootstrap and every post-audit or `project setup
//! --build` pass run through the shared setup-image pass, so they share
//! ready's build leases, source selection, local builder and identity-bound
//! import. On an importing runtime the base stays in the source store; only
//! agent images are installed into the runtime.
use super::*;
use crate::engine::image_prep::setup_images::{
    prepare_setup_images, SetupImageScope, SetupImageStatus, SetupImageSteps, SetupImages,
};
use crate::engine::image_prep::{AgentImagePreparer, BuildPolicy, ImageBuildContext};

impl InitEngine {
    fn imports_images(&self) -> bool {
        self.runtime.capabilities().image_acquisition
            == crate::engine::agent_runtime::ImageAcquisition::Import
    }

    /// The run's preparer, made once the setup choices are final. A building
    /// runtime never reads builtin configuration.
    fn preparer(&mut self) -> Result<&mut AgentImagePreparer, EngineError> {
        if self.image_preparer.is_none() {
            let setup = &self.options.setup_root;
            let context = ImageBuildContext {
                git_root: setup.path().to_path_buf(),
                project_dockerfile: self.dockerfile_path.clone(),
                default_agent: self.options.agent.as_str().to_string(),
            };
            let data_home = crate::data::fs::data_paths::data_home(self.session.env())?.into();
            let preparer = if self.imports_images() {
                AgentImagePreparer::new(
                    self.session.effective_config().builtin_settings()?,
                    self.runtime.clone(),
                    data_home,
                    context,
                )
            } else {
                AgentImagePreparer::for_building_runtime(self.runtime.clone(), data_home, context)
            }
            .with_default_source_agent(self.session.configured_agent().as_str())
            .with_setup_root(setup.clone())
            .with_definition_env(self.session.env().clone())
            .with_cancel(&self.options.cancel);
            self.image_preparer = Some(match &self.options.local_builder {
                Some(builder) => preparer.with_local_builder(builder.clone()),
                None => preparer,
            });
        }
        Ok(self.image_preparer.as_mut().expect("initialized above"))
    }

    /// Prepare `scope`'s images of the setup root, forcing every build.
    async fn setup_images(
        &mut self,
        scope: SetupImageScope,
        steps: SetupImageSteps,
        frontend: &mut dyn InitFrontend,
    ) -> SetupImageStatus {
        let session = self.session.clone();
        let setup = self.options.setup_root.clone();
        let selected = self.options.agent.clone();
        let preparer = match self.preparer() {
            Ok(preparer) => preparer,
            Err(error) => {
                let status = StepStatus::Failed(error.to_string());
                frontend.report_step_status(&steps.base, status.clone());
                return SetupImageStatus::failed(status);
            }
        };
        let images = SetupImages {
            session: &session,
            setup: &setup,
            selected: selected.as_str(),
            scope,
            policy: BuildPolicy::Ready {
                build: true,
                no_cache: false,
                refresh: false,
            },
            steps: Some(steps),
        };
        prepare_setup_images(preparer, &images, frontend).await
    }

    /// The audit bootstrap: the base image, then the audit agent's image.
    pub(super) async fn bootstrap_images(
        &mut self,
        frontend: &mut dyn InitFrontend,
    ) -> SetupImageStatus {
        let steps = SetupImageSteps {
            base: InitStep::BuildBaseImage.into(),
            agent: |_| InitStep::BuildAgentImage.into(),
        };
        self.setup_images(SetupImageScope::Selected, steps, frontend)
            .await
    }

    /// Every trusted project image, prepared again: after a successful audit,
    /// and for `project setup --build`.
    pub(crate) async fn rebuild_setup_images(
        &mut self,
        frontend: &mut dyn InitFrontend,
    ) -> SetupImageStatus {
        let base = if self.summary.audit == StepStatus::Done {
            InitStep::RebuildingAfterAudit
        } else {
            InitStep::BuildBaseImage
        };
        let steps = SetupImageSteps {
            base: base.into(),
            agent: |_| InitStep::BuildAgentImage.into(),
        };
        self.setup_images(SetupImageScope::All, steps, frontend)
            .await
    }

    /// After an audit, an importing runtime can only pick up the edited
    /// Dockerfiles when its local builder builds the default image.
    pub(super) async fn rebuild_after_audit(
        &mut self,
        frontend: &mut dyn InitFrontend,
    ) -> SetupImageStatus {
        if self.imports_images()
            && !self
                .preparer()
                .is_ok_and(AgentImagePreparer::can_rebuild_default)
        {
            return SetupImageStatus::failed(StepStatus::Failed("the Dockerfile audit finished, but images cannot be rebuilt with this source; enable runtime.builtin.builder.enabled and select apple-local or docker-local, or rebuild and import the changed images externally".into()));
        }
        self.rebuild_setup_images(frontend).await
    }
}
