//! Read-only image preparation decisions for the workflow prerequisite review.
//! These run inside the preflight's bounded probe workers. They never provision
//! recipes, take build leases, acquire images or alter pending-build receipts.
use super::*;
use crate::data::image_inputs::{project_inputs_at, DirBuildContext};
use crate::data::session::{AgentName, Session};
use crate::engine::agent::{preview_agent_dockerfile, AgentRegistry};
use crate::engine::agent_runtime::ImageAcquisition;
use crate::engine::container::BuildControl;
use crate::engine::oci::SourceImage;

/// A repository's project inputs hash, read through the one recipe reader
/// review, refresh and builds use (tests compare installed labels with it).
#[cfg(test)]
pub(crate) fn project_inputs_from_disk(
    root: &std::path::Path,
    dockerfile: &std::path::Path,
) -> Result<Option<crate::data::image_inputs::InputsHash>, EngineError> {
    Ok(
        crate::engine::agent::image_freshness::RecipeReader::repository(root)
            .read_project(dockerfile)?
            .map(|(_, inputs)| inputs.hash),
    )
}

/// `None` means no preparation is needed; `Some` explains the pending work.
pub(crate) fn workflow_image_preparation(
    runtime: Arc<dyn AgentRuntimeEngine>,
    session: &Session,
    agent: &str,
    tag: &str,
) -> Result<Option<String>, EngineError> {
    if runtime.capabilities().image_acquisition == ImageAcquisition::Kit {
        return Ok(None);
    }
    if !runtime.image_exists(tag)? {
        return Ok(Some(format!(
            "image {tag} must be prepared before the workflow starts"
        )));
    }
    // Lease provisioning already chose immutable content-keyed tags. Do not
    // compare them to the checkout's ordinary, folder-named images.
    if session.lease_images().is_some() {
        return Ok(None);
    }
    let config = session.effective_config();
    let setup = super::image_setup_root(session);
    let context =
        ImageBuildContext::for_setup_root(&setup, &config, session.configured_agent().as_str());
    let home = crate::data::fs::data_paths::data_home(session.env())?.into_path_buf();
    let definition = AgentRegistry::resolve_for_session(session, &AgentName::new(agent)?)?;
    let mut preparer = if runtime.capabilities().image_acquisition == ImageAcquisition::Import {
        AgentImagePreparer::new(config.builtin_settings()?, runtime, home, context)
    } else {
        AgentImagePreparer::for_runtime(runtime, home, context)
    }
    .with_setup_root(setup)
    .with_definition_env(session.env().clone())
    .with_definition(definition);
    preparer.preparation_reason(tag, agent)
}

impl ImageFreshness {
    fn preparation_reason(&self, tag: &str) -> Option<String> {
        match self {
            Self::Fresh(_) => None,
            Self::Stale(_) => Some(format!(
                "image {tag} is out of date with its build inputs; rebuild required"
            )),
            Self::Unlabelled(_) => {
                Some(format!("image {tag} has no inputs label; rebuild required"))
            }
            Self::Missing => Some(format!("image {tag} is missing; preparation required")),
        }
    }
}

impl AgentImagePreparer {
    pub(crate) fn preparation_reason(
        &mut self,
        tag: &str,
        agent: &str,
    ) -> Result<Option<String>, EngineError> {
        let root = self.context.git_root.clone();
        let project_tag = self.project_tag();
        if self.runtime.capabilities().image_acquisition == ImageAcquisition::Build {
            let project = self.runtime.inspect_image(&project_tag)?;
            let Some(project) = project else {
                return Ok(Some(format!(
                    "project image {project_tag} is missing; run awman ready"
                )));
            };
            if let Some(expected) = self.session_inputs().project_inputs()? {
                if let Some(reason) = ImageFreshness::from_image(Some(project.clone()), &expected)
                    .preparation_reason(&project_tag)
                {
                    return Ok(Some(format!(
                        "{reason}; agent image {tag} must be refreshed after it"
                    )));
                }
            }
            let Some(recipe) = self.preview_recipe(agent, &project_tag)? else {
                return Ok(Some(format!("image {tag} requires its agent Dockerfile to be downloaded before freshness can be checked")));
            };
            let expected = self
                .session_inputs()
                .agent_inputs(agent, &recipe, &project.id);
            return Ok(self.freshness(tag, &expected)?.preparation_reason(tag));
        }

        let plan = self.plan(tag, agent);
        if let Some(error) = plan.error.or(plan.pinned_default) {
            return Err(EngineError::Other(error));
        }
        let Some(source) = plan.source else {
            return Ok(None); // Preparation also retains an installed image without a source.
        };
        if let Some(store) = &source.store_key {
            let key = PendingBuildKey {
                store: store.clone(),
                reference: Self::normalize_build_reference(&source.reference),
                platform: source.platform.clone(),
                install_tag: tag.into(),
            };
            if self.pending_builds.load(&key)?.is_some() {
                return Ok(Some(format!(
                    "image {tag} has a successful build awaiting import"
                )));
            }
        }
        let mut expected_built_identity = None;
        if let BuilderSelection::Local(target) = plan.selection {
            let builder = self.builder();
            let control = BuildControl::source_build(self.cancel.clone());
            // Source builds use the default project recipe when none exists.
            let expected = self.session_inputs().project_inputs()?.unwrap_or_else(|| {
                project_inputs_at(
                    None,
                    &DirBuildContext::new(&root),
                    &self
                        .context
                        .project_dockerfile
                        .strip_prefix(&root)
                        .unwrap_or(&self.context.project_dockerfile)
                        .to_string_lossy(),
                )
                .hash
            });
            let parent = ImageFreshness::from_image(
                builder.inspect_metadata(&target, &project_tag, &control)?,
                &expected,
            );
            if let Some(reason) = parent.preparation_reason(&project_tag) {
                return Ok(Some(format!(
                    "{reason}; agent image {tag} must be prepared and imported after it"
                )));
            }
            let ImageFreshness::Fresh(parent) = parent else {
                unreachable!()
            };
            let Some(recipe) = self.preview_recipe(agent, &project_tag)? else {
                return Ok(Some(format!("image {tag} requires its agent Dockerfile before source freshness can be checked")));
            };
            let expected = self
                .session_inputs()
                .agent_inputs(agent, &recipe, &parent.id);
            let image = ImageFreshness::from_image(
                builder.inspect_metadata(&target, &source.reference, &control)?,
                &expected,
            );
            if let Some(reason) = image.preparation_reason(&source.reference) {
                return Ok(Some(reason));
            }
            match builder.inspect(&target, &source.reference, &source.platform, &control)? {
                SourceImage::Present(identity) => expected_built_identity = Some(identity),
                SourceImage::Absent => {
                    return Ok(Some(format!(
                        "source image for {tag} must be rebuilt and imported"
                    )))
                }
                SourceImage::Unbound => {}
            }
        }
        let request = ImageImportRequest {
            labels: Default::default(),
            tag: tag.into(),
            source: source.source,
            platform: source.platform,
            refresh: false,
            expected_built_identity,
            immutable_export_selector: None,
            registries: self.image_sources.registries.clone(),
        };
        Ok((!self.runtime.image_matches_source(&request)?)
            .then(|| format!("image {tag} must be imported from the configured source")))
    }

    /// The agent recipe a build would use (the one on disk, or the one
    /// provisioning would write) with its ignore policies, read through the
    /// root's recipe reader.
    fn preview_recipe(
        &mut self,
        agent: &str,
        project_tag: &str,
    ) -> Result<Option<crate::engine::agent::image_freshness::Recipe>, EngineError> {
        let definition = self.definition(agent)?;
        let inputs = self.session_inputs();
        let recipes = inputs.recipes();
        let Some(bytes) =
            preview_agent_dockerfile(&definition, &recipes, project_tag)?.effective_bytes()
        else {
            return Ok(None);
        };
        recipes
            .with_ignores(&inputs.agent_dockerfile(agent), bytes)
            .map(Some)
    }
}
