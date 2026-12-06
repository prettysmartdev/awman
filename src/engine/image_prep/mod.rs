//! Session-scoped, source-matched image preparation for importing runtimes.
//! Builds and imports have separate outcomes. The policy is supplied by the
//! caller; source selection, receipts and locks are owned here.
use crate::data::config::image_source::ImageSourceKind;
use crate::data::config::{env::Env, resolved_builtin::ResolvedBuiltinConfig};
use crate::data::image_build_lock::{BuildStoreKey, ImageBuildLease, ImageBuildLockStore};
use crate::data::image_build_state::{PendingBuildKey, PendingBuiltImage, PendingBuiltImageStore};
use crate::data::oci_identity::BuiltImageIdentity;
use crate::data::ready_image::{
    ReadyBaseImageResult, ReadyImagePlan, ReadyImageResult, ReadyImageWarning,
};
use crate::data::setup_step::{ReadyStep, SetupStep};
use crate::data::step_status::StepStatus;
use crate::engine::agent_runtime::{AgentRuntimeEngine, ImageImportRequest};
use crate::engine::error::EngineError;
use crate::engine::oci::resolve::BuilderSelection;
use crate::engine::oci::{BuildHint, ImageSourceResolver, ImageSources, ResolvedImageSource};
use build::BuildPreparation;
use builder::{BuildRequest, HostLocalImageBuilder, LocalImageBuilder};

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::Arc;

pub(crate) mod bridge;
mod build;
mod readiness;
pub(crate) use readiness::project_inputs_from_disk;
pub(crate) use readiness::workflow_image_preparation;
pub(crate) mod freshness;
pub(crate) use freshness::label_runtime_build;
pub use freshness::{
    repo_key, setup_repo_key, ImageBuildOutcome, ImageBuildSpec, ImageFreshness,
    PreparedSourceImage,
};
pub mod builder;
#[cfg(test)]
pub(crate) mod contracts;
pub(crate) mod helpers;
pub(crate) mod setup_images;
pub use bridge::ImageImporter;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BuildPolicy {
    Ready {
        build: bool,
        no_cache: bool,
        refresh: bool,
    },
    SessionSetup,
    ImportOnly,
    CheckOnly,
}
impl BuildPolicy {
    fn allows_build(self) -> bool {
        matches!(self, Self::Ready { .. } | Self::SessionSetup)
    }
    /// Whether an installed image is built again. Otherwise a building
    /// runtime keeps an installed tag (`ready` is idempotent).
    pub(crate) fn forces_build(self) -> bool {
        matches!(self, Self::Ready { build: true, .. })
    }
    pub(crate) fn no_cache(self) -> bool {
        matches!(self, Self::Ready { no_cache: true, .. })
    }
    // WI 0125: --refresh refreshes templates, not image acquisition. Only
    // --build/--no-cache force acquisition when the builder is disabled.
    fn refresh_import(self) -> bool {
        self.forces_build() || self.no_cache()
    }
    pub(crate) fn audit_rebuild(self) -> Self {
        match self {
            Self::Ready {
                no_cache, refresh, ..
            } => Self::Ready {
                build: true,
                no_cache,
                refresh,
            },
            other => other,
        }
    }
}

pub struct AgentImageRequest<'a> {
    pub tag: &'a str,
    pub agent: &'a str,
    pub policy: BuildPolicy,
}

/// The one Dockerfile rule for builds, provenance hints and check-only errors.
#[derive(Debug, Clone)]
pub struct ImageBuildContext {
    pub git_root: PathBuf,
    pub project_dockerfile: PathBuf,
    pub default_agent: String,
}
impl ImageBuildContext {
    /// The session's image root: its project-owned setup folder when the
    /// session is pinned to one, else its git root (unchanged behaviour).
    /// Callers building images should also pass [`image_setup_root`] to
    /// [`AgentImagePreparer::with_setup_root`] so tags use the pinned
    /// project identity.
    pub fn for_session(session: &crate::data::session::Session, default_agent: &str) -> Self {
        Self::for_setup_root(
            &image_setup_root(session),
            &session.effective_config(),
            default_agent,
        )
    }
    /// The build context for `root`: Dockerfiles and the configured
    /// `runtime.dockerfile` resolve against the setup root, and the root is
    /// the build context. Never another bound repository.
    pub fn for_setup_root(
        root: &crate::data::project::SetupRoot,
        config: &crate::data::config::EffectiveConfig,
        default_agent: &str,
    ) -> Self {
        Self::for_repo(root.path(), config, default_agent)
    }
    pub fn for_repo(
        git_root: &std::path::Path,
        config: &crate::data::config::EffectiveConfig,
        default_agent: &str,
    ) -> Self {
        Self {
            git_root: git_root.to_path_buf(),
            project_dockerfile: config.dockerfile_path(git_root),
            default_agent: default_agent.to_string(),
        }
    }
    pub fn hint(&self, agent: &str) -> BuildHint {
        BuildHint {
            agent_dockerfile: crate::data::RepoDockerfilePaths::new(&self.git_root)
                .agent_dockerfile(agent),
            project: Some((
                self.project_dockerfile.clone(),
                crate::data::image_tags::project_image_tag(&self.git_root),
            )),
            context: self.git_root.clone(),
        }
    }
}

pub trait ImagePreparationSink: crate::data::message::UserMessageSink {
    fn report_step(&mut self, step: &SetupStep, status: StepStatus);
    fn build_started(&mut self, _tag: &str) {}
    fn build_output(&mut self, line: &str) {
        self.report_step(&SetupStep::output(line), StepStatus::Running);
    }
    fn build_finished(&mut self, _tag: &str, _error: Option<&str>) {}
}
impl<T: crate::engine::agent::AgentImageFrontend + ?Sized> ImagePreparationSink for T {
    fn report_step(&mut self, step: &SetupStep, status: StepStatus) {
        self.report_step_status(step, status);
    }
}
/// Message-only callers do not expose ready's phase or execution frontend.
pub struct MessageSink<'a>(pub &'a mut dyn crate::data::message::UserMessageSink);
impl crate::data::message::UserMessageSink for MessageSink<'_> {
    fn write_message(&mut self, message: crate::data::message::UserMessage) {
        self.0.write_message(message);
    }
    fn replay_queued(&mut self) {
        self.0.replay_queued();
    }
    fn report_image_stale(&mut self, warning: &crate::data::execution_event::ImageStaleWarning) {
        self.0.report_image_stale(warning);
    }
}
impl ImagePreparationSink for MessageSink<'_> {
    fn report_step(&mut self, _: &SetupStep, _: StepStatus) {}
}

#[derive(Clone)]
struct ImagePlan {
    source: Option<ResolvedImageSource>,
    // Keep display metadata even if freezing the endpoint fails. Layer 0
    // has already validated these source specifications.
    source_description: Option<(ImageSourceKind, String)>,
    selection: BuilderSelection,
    error: Option<String>,
    pinned_default: Option<String>,
}

pub struct AgentImagePreparer {
    definition_env: crate::data::config::env::EnvSnapshot,
    definitions: HashMap<String, crate::engine::agent::ResolvedAgent>,
    runtime: Arc<dyn AgentRuntimeEngine>,
    context: ImageBuildContext,
    default_source_agent: String,
    image_sources: ImageSources,
    builder_enabled: bool,
    local_builder: Option<Arc<dyn LocalImageBuilder>>,
    image_importer: Arc<dyn ImageImporter>,
    build_locks: ImageBuildLockStore,
    pending_builds: PendingBuiltImageStore,
    recipe_root: PathBuf,
    data_home: PathBuf,
    prepared_bases: HashMap<(BuildStoreKey, String), Result<(), String>>,
    base_results: Vec<ReadyBaseImageResult>,
    prevalidation_failures: HashMap<String, String>,
    validated_policy: Option<BuildPolicy>,
    plans: HashMap<(String, String), ImagePlan>,
    warned_tags: HashSet<String>,
    last_build_inputs: Option<crate::data::image_inputs::InputsHash>,
    last_installed_inputs: Option<String>,
    cancel: crate::engine::oci::CancelToken,
    /// The typed setup root whose image family this preparer builds. `None`
    /// derives tags from `context.git_root` as before (Default and
    /// primary-repo sessions); a project-owned root uses its pinned identity.
    setup_root: Option<crate::data::project::SetupRoot>,
}
impl AgentImagePreparer {
    /// Build and import with `builder` instead of the host builder.
    pub(crate) fn with_local_builder(mut self, builder: Arc<dyn LocalImageBuilder>) -> Self {
        self.local_builder = Some(builder);
        self
    }

    /// On-demand preparation shared by launches and workflow prerequisites.
    /// An enabled local builder checks installed images' source inputs too.
    /// Disabled/unusable builders retain the caller's check/import policy.
    pub async fn missing_image_policy(
        &mut self,
        tag: &str,
        agent: &str,
        fallback: BuildPolicy,
    ) -> Result<BuildPolicy, EngineError> {
        if self.builder_enabled
            && (!self.installed(tag).await?
                || matches!(self.plan(tag, agent).selection, BuilderSelection::Local(_)))
            && matches!(
                self.missing_image_plan(tag, agent),
                ReadyImagePlan::BuildAndImport | ReadyImagePlan::Import
            )
        {
            Ok(BuildPolicy::SessionSetup)
        } else {
            Ok(fallback)
        }
    }

    pub fn new(
        resolved: ResolvedBuiltinConfig,
        runtime: Arc<dyn AgentRuntimeEngine>,
        data_home: PathBuf,
        context: ImageBuildContext,
    ) -> Self {
        Self::with_inputs(
            ImageSources::from_resolved(&resolved),
            resolved.builder_enabled,
            runtime,
            data_home,
            context,
        )
    }
    fn with_inputs(
        image_sources: ImageSources,
        builder_enabled: bool,
        runtime: Arc<dyn AgentRuntimeEngine>,
        data_home: PathBuf,
        context: ImageBuildContext,
    ) -> Self {
        Self {
            definition_env: Env::from_process(),
            definitions: HashMap::new(),
            image_sources,
            builder_enabled,
            image_importer: Arc::new(bridge::RuntimeImageImporter(runtime.clone())),
            runtime,
            default_source_agent: context.default_agent.clone(),
            context,
            local_builder: None,
            build_locks: ImageBuildLockStore::under_data_home(&data_home),
            pending_builds: PendingBuiltImageStore::under_data_home(&data_home),
            recipe_root: data_home.join("image-recipes"),
            data_home,
            prepared_bases: HashMap::new(),
            base_results: Vec::new(),
            prevalidation_failures: HashMap::new(),
            validated_policy: None,
            plans: HashMap::new(),
            warned_tags: HashSet::new(),
            last_build_inputs: None,
            last_installed_inputs: None,
            cancel: crate::engine::oci::CancelToken::new(),
            setup_root: None,
        }
    }
    /// Keep pinned-source ownership separate from the invocation's required image.
    pub(crate) fn with_default_source_agent(mut self, agent: &str) -> Self {
        self.default_source_agent = agent.to_string();
        self.plans.clear();
        self
    }
    pub fn with_definition_env(mut self, env: crate::data::config::env::EnvSnapshot) -> Self {
        self.definition_env = env;
        self
    }
    pub fn with_definition(mut self, def: crate::engine::agent::ResolvedAgent) -> Self {
        self.set_definition(def);
        self
    }
    pub(crate) fn set_definition(&mut self, def: crate::engine::agent::ResolvedAgent) {
        self.definitions.insert(def.name.clone(), def);
    }
    /// A preparer for a runtime that builds its own images (Docker, Apple
    /// Containers). It owns only the Dockerfile-path rule and the build
    /// bookkeeping; it has no image sources and no builder, because builtin
    /// configuration does not apply to that runtime and is never read.
    pub fn for_building_runtime(
        runtime: Arc<dyn AgentRuntimeEngine>,
        data_home: PathBuf,
        context: ImageBuildContext,
    ) -> Self {
        Self::with_inputs(ImageSources::default(), false, runtime, data_home, context)
    }

    /// Stop builds and imports when the invocation's `cancel` fires.
    pub(crate) fn with_cancel(mut self, cancel: &tokio_util::sync::CancellationToken) -> Self {
        self.cancel = crate::engine::oci::CancelToken::child_of(cancel);
        self
    }
    pub fn cancel_token(&self) -> crate::engine::oci::CancelToken {
        self.cancel.clone()
    }
    pub fn take_base_results(&mut self) -> Vec<ReadyBaseImageResult> {
        std::mem::take(&mut self.base_results)
    }
    pub(crate) fn reset_bases(&mut self) {
        self.prepared_bases.clear();
        self.validated_policy = None;
    }
    pub(crate) fn project_dockerfile(&self) -> &std::path::Path {
        &self.context.project_dockerfile
    }
    /// Whether `tag` is in the runtime's image store, asked on the blocking
    /// pool. A failed lookup fails closed with
    /// [`EngineError::ImageUnverifiable`], the same rule a run's image
    /// decision uses: treating it as absent would start a build (or report
    /// a missing image) the runtime never confirmed, and treating it as
    /// present would reuse an image nobody checked.
    pub(crate) async fn installed(&self, tag: &str) -> Result<bool, EngineError> {
        let runtime = self.runtime.clone();
        let lookup = tag.to_string();
        self.blocking(move || runtime.image_exists(&lookup))
            .await?
            .map_err(|source| EngineError::ImageUnverifiable {
                tag: tag.to_string(),
                source: Box::new(source),
            })
    }
    /// This preparer's image family as session image inputs: its root,
    /// project Dockerfile, environment, data home and setup root.
    pub(crate) fn session_inputs(
        &self,
    ) -> crate::engine::agent::image_freshness::SessionImageInputs {
        crate::engine::agent::image_freshness::SessionImageInputs {
            git_root: self.context.git_root.clone(),
            project_dockerfile: self.context.project_dockerfile.clone(),
            env: self.definition_env.clone(),
            data_home: self.data_home.clone(),
            setup_root: self.setup_root.clone(),
        }
    }
    fn builder(&mut self) -> Arc<dyn LocalImageBuilder> {
        self.local_builder
            .get_or_insert_with(|| {
                Arc::new(HostLocalImageBuilder::with_env(self.definition_env.clone()))
            })
            .clone()
    }
    fn plan(&mut self, tag: &str, agent: &str) -> ImagePlan {
        self.plans
            .entry((tag.to_string(), agent.to_string()))
            .or_insert_with(|| {
                let source_description = self
                    .image_sources
                    .images
                    .get(tag)
                    .or(self.image_sources.default.as_ref())
                    .map(|spec| (spec.kind(), spec.reference_or(tag)));
                // Resolution and acquisition use the same instance snapshot,
                // including its endpoint, proxy and credential variables.
                let resolved = ImageSourceResolver::new(&self.image_sources, &self.definition_env)
                    .with_builder_enabled(self.builder_enabled)
                    .resolve_for_image(
                        tag,
                        &self.context.hint(agent),
                        crate::data::oci_identity::OciPlatform::host_linux(),
                    );
                let error = match &resolved {
                    Err(EngineError::ImageSourceUnconfigured { .. }) => None,
                    Err(e) => Some(e.to_string()),
                    _ => None,
                };
                let source = resolved.ok();
                let selection =
                    BuilderSelection::from_source(source.as_ref(), self.builder_enabled);
                let pinned_default = if agent != self.default_source_agent
                    && !self.image_sources.images.contains_key(tag)
                {
                    self.image_sources.default.as_ref().and_then(|spec| {
                        let single_image = spec.names_single_image(tag);
                        if single_image {
                            Some(format!(
                                "`runtime.builtin.imageSource` ({}) names a single image; add a \
                                 `runtime.builtin.images` entry for {tag} to import it",
                                spec.kind()
                            ))
                        } else {
                            None
                        }
                    })
                } else {
                    None
                };
                ImagePlan {
                    source,
                    source_description,
                    selection,
                    error,
                    pinned_default,
                }
            })
            .clone()
    }
    /// What `awman ready --build` would do for `tag` if it is missing,
    /// from this session's source and builder selection for that image.
    /// Never probes a builder or contacts a source.
    pub fn missing_image_plan(&mut self, tag: &str, agent: &str) -> ReadyImagePlan {
        self.prevalidate_build_targets(BuildPolicy::Ready {
            build: true,
            no_cache: false,
            refresh: false,
        });
        let plan = self.plan(tag, agent);
        if plan.pinned_default.is_some() || plan.error.is_some() || plan.source.is_none() {
            return ReadyImagePlan::ConfigureSource;
        }
        match plan.selection {
            BuilderSelection::Local(_)
                if self.prevalidation_failures.contains_key(tag)
                    || plan
                        .source
                        .as_ref()
                        .is_some_and(|source| source.reference.contains('@')) =>
            {
                ReadyImagePlan::ConfigureBuildOutput
            }
            BuilderSelection::Local(_) => ReadyImagePlan::BuildAndImport,
            _ => ReadyImagePlan::Import,
        }
    }

    /// Why a successful audit's preparation pass cannot run, if it cannot:
    /// an importing runtime picks up the edited setup files only when a
    /// source is configured for the default agent image (its
    /// `runtime.builtin.images` entry, else `runtime.builtin.imageSource`)
    /// and the local builder builds it. `init`, `project setup` and `ready
    /// --refresh` all warn with this and skip the pass.
    pub(crate) fn audit_rebuild_unavailable(&mut self) -> Option<ReadyImageWarning> {
        if self.runtime.capabilities().image_acquisition
            != crate::engine::agent_runtime::ImageAcquisition::Import
        {
            return None;
        }
        let agent = self.context.default_agent.clone();
        let tag = self.agent_tag(&agent);
        let source_configured =
            self.image_sources.default.is_some() || self.image_sources.images.contains_key(&tag);
        let builds = matches!(
            self.plan(&tag, &agent).selection,
            BuilderSelection::Local(_)
        );
        (!source_configured || !builds)
            .then_some(ReadyImageWarning::AuditRebuildUnavailable { source_configured })
    }

    /// Check all outputs before the first write, using the same cached plans
    /// preparation and the audit pass will consume. Never probes a builder.
    pub(crate) fn prevalidate_build_targets(&mut self, policy: BuildPolicy) {
        if !policy.allows_build() || self.validated_policy == Some(policy) {
            return;
        }
        self.validated_policy = Some(policy);
        self.prevalidation_failures.clear();
        let mut agents = vec![self.context.default_agent.clone()];
        if policy.forces_build() {
            for (agent, _) in crate::data::RepoDockerfilePaths::new(&self.context.git_root)
                .discover_agent_dockerfiles()
            {
                if !agents.contains(&agent) {
                    agents.push(agent);
                }
            }
        }
        let project_tag = self.project_tag();
        let project_ref = AgentImagePreparer::normalize_build_reference(&project_tag);
        let mut outputs = HashMap::<(BuildStoreKey, String), Vec<String>>::new();
        for agent in agents {
            let tag = self.agent_tag(&agent);
            let plan = self.plan(&tag, &agent);
            if plan.pinned_default.is_some() {
                continue;
            }
            if let Some(error) = plan.error {
                self.prevalidation_failures.insert(tag, error);
                continue;
            }
            if !matches!(plan.selection, BuilderSelection::Local(_)) {
                continue;
            }
            let resolved = plan.source.expect("local selection has a source");
            let error = crate::engine::oci::docker_engine::validate_reference(&resolved.reference)
                .err()
                .map(|e| e.to_string())
                .or_else(|| {
                    if policy.forces_build() && resolved.reference.contains('@') {
                        Some(format!(
                            "{tag}: digest-addressed image references are not writable build outputs"
                        ))
                    } else if AgentImagePreparer::normalize_build_reference(&resolved.reference) == project_ref {
                        Some(format!(
                            "{tag}: agent build output collides with project base image {project_tag}"
                        ))
                    } else {
                        None
                    }
                });
            if let Some(error) = error {
                self.prevalidation_failures.insert(tag, error);
                continue;
            }
            outputs
                .entry((
                    resolved.store_key.expect("local store"),
                    AgentImagePreparer::normalize_build_reference(&resolved.reference),
                ))
                .or_default()
                .push(tag);
        }
        for ((_, reference), tags) in outputs {
            if tags.len() < 2 {
                continue;
            }
            let names = tags.join(", ");
            for tag in tags {
                let error = format!(
                    "{names} target the same local image reference {reference}; \
                     give each agent its own `runtime.builtin.images` entry"
                );
                self.prevalidation_failures.insert(tag, error);
            }
        }
    }
}

mod on_demand;
pub(crate) use on_demand::stage_error;
mod prepare;

/// The setup root a session's images are built from and named after.
///
/// A session pinned to project-owned setup uses that project folder and its
/// pinned identity. Every other session keeps its git root, exactly as
/// image preparation always has (a worktree session builds from its own
/// checkout); a primary-repo project's git root is its pinned primary.
pub fn image_setup_root(
    session: &crate::data::session::Session,
) -> crate::data::project::SetupRoot {
    match session.setup_root() {
        root @ crate::data::project::SetupRoot::Project { .. } => root,
        crate::data::project::SetupRoot::Repo { .. } => crate::data::project::SetupRoot::Repo {
            root: session.git_root().to_path_buf(),
        },
    }
}

impl AgentImagePreparer {
    /// Name and label images after `root` (see [`image_setup_root`]). A
    /// project-owned root gives `awman-project-<dir>-<id8>` tags, never the
    /// folder-derived family a repository with the same name would use.
    pub fn with_setup_root(mut self, root: crate::data::project::SetupRoot) -> Self {
        self.setup_root = root.is_project_owned().then_some(root);
        self.plans.clear();
        self
    }
    /// The base image tag of this preparer's image family.
    pub(crate) fn project_tag(&self) -> String {
        match &self.setup_root {
            Some(root) => crate::data::image_tags::setup_project_image_tag(root),
            None => crate::data::image_tags::project_image_tag(&self.context.git_root),
        }
    }
    /// The agent image tag of this preparer's image family.
    pub(crate) fn agent_tag(&self, agent: &str) -> String {
        match &self.setup_root {
            Some(root) => crate::data::image_tags::setup_agent_image_tag(root, agent),
            None => crate::data::image_tags::agent_image_tag(&self.context.git_root, agent),
        }
    }
}
impl AgentImagePreparer {
    /// The `dev.awman.repo` label value of this preparer's image family.
    pub(crate) fn repo_key(&self) -> crate::data::image_inputs::RepoKey {
        match &self.setup_root {
            Some(root) => freshness::setup_repo_key(root, &self.definition_env),
            None => freshness::repo_key(&self.context.git_root, &self.definition_env),
        }
    }
}
