//! Rebuild stale project and agent images before a session (WI 0163).
//!
//! A session's named tags (`project_image_tag`, `agent_image_tag`, including a
//! squad task's `squad-<slug>` stem) carry the `dev.awman.inputs` label of the
//! working tree they were built from. Before a session or workflow launches,
//! [`refresh_stale_images`] hashes the working tree's inputs with Layer 0's
//! pure functions and compares them with the installed tags' labels. A
//! mismatch, or an image without the label, is rebuilt under the shared build
//! lease: the project image first, then each agent image, whose hash covers
//! the (possibly new) project image id.
//!
//! The policy is warn-and-continue. A rebuild that fails keeps the previous
//! image and reports a structured [`ImageStaleWarning`] through
//! [`UserMessageSink::report_image_stale`], so a session that repairs a
//! broken `Dockerfile.dev` can still run. A *missing* image is never handled
//! here: callers keep their existing missing-image behaviour (build it, or
//! fail with `AgentRequiresProjectImage`). `ready --build` does not use this
//! path and still fails hard.
//!
//! Only runtimes that build images themselves (Docker, Apple Containers) are
//! checked. Importing runtimes acquire images through their configured source
//! and are left to that path.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::data::config::effective::EffectiveConfig;
use crate::data::config::env::EnvSnapshot;
use crate::data::execution_event::{ImageStaleWarning, StaleImageKind};
use crate::data::image_build_lock::BuildStoreKey;
use crate::data::image_inputs::{InputsHash, INPUTS_LABEL};
use crate::data::image_tags::{agent_image_tag, project_image_tag};
use crate::data::message::{MessageLevel, UserMessage};
use crate::data::repo_dockerfile_paths::RepoDockerfilePaths;
use crate::engine::agent_runtime::{AgentRuntimeEngine, ImageAcquisition};
use crate::engine::container::runtime::ImageMetadata;
use crate::engine::container::BuildRequest;
use crate::engine::error::EngineError;
use crate::engine::image_prep::{
    AgentImagePreparer, ImageBuildContext, ImageBuildOutcome, ImageBuildSpec, ImageFreshness,
    ImagePreparationSink,
};

/// Longest `reason` carried by an `image_stale` warning.
const MAX_REASON_CHARS: usize = 300;

/// Where a session's images come from: the repository (or squad task
/// workspace) root and the project Dockerfile it builds with.
#[derive(Debug, Clone)]
pub struct SessionImageInputs {
    pub git_root: PathBuf,
    /// The configured project Dockerfile (`runtime.dockerfile` honoured).
    pub project_dockerfile: PathBuf,
    /// The environment used for repository attribution and the Docker
    /// endpoint that keys the build lease.
    pub env: EnvSnapshot,
    /// Root of the per-user build-lease directory.
    pub data_home: PathBuf,
    /// The typed project-owned setup root, when the images belong to one:
    /// tags and repo labels then come from its pinned identity, and
    /// `git_root` is that project folder (the only build context).
    pub setup_root: Option<crate::data::project::SetupRoot>,
    /// Read recipes as agent-writable setup (bounded, regular files, never
    /// through a link), as a project-owned root's always are. Set for a
    /// worker lease's pulled checkout ([`Self::confined`]).
    pub(crate) confine_recipes: bool,
    /// The run pins the identity of the images it runs (a squad directory
    /// task), so an installed image that cannot be inspected fails the pass
    /// as it does for a project-owned root ([`Self::pinned`]).
    pub(crate) pin_identity: bool,
}

impl SessionImageInputs {
    pub fn for_repo(git_root: &Path, config: &EffectiveConfig) -> Result<Self, EngineError> {
        Ok(Self {
            git_root: git_root.to_path_buf(),
            project_dockerfile: config.dockerfile_path(git_root),
            env: config.env().clone(),
            data_home: crate::data::fs::data_paths::data_home(config.env())?.into(),
            setup_root: None,
            confine_recipes: false,
            pin_identity: false,
        })
    }

    /// Inputs rooted at an explicit image root with an explicit project
    /// Dockerfile. A squad directory task builds from its task-owned image
    /// context (WI 0105), whatever `runtime.dockerfile` says and wherever its
    /// working tree is mounted from.
    /// Inputs for a typed setup root (see
    /// [`crate::engine::image_prep::image_setup_root`]): a project-owned root
    /// builds from the project folder with project-family tags; a repository
    /// root is [`Self::for_repo`].
    pub fn for_setup_root(
        root: &crate::data::project::SetupRoot,
        config: &EffectiveConfig,
    ) -> Result<Self, EngineError> {
        let mut inputs = Self::for_repo(root.path(), config)?;
        if root.is_project_owned() {
            inputs.setup_root = Some(root.clone());
        }
        Ok(inputs)
    }

    /// Inputs for `session`'s image setup root. A session whose images are
    /// pinned (a squad directory task's prepared set, a worker lease's
    /// content-keyed images) carries that pin: its inputs fail closed on an
    /// image they cannot inspect, as the run that pinned them did.
    pub fn for_session(session: &crate::data::session::Session) -> Result<Self, EngineError> {
        let inputs = Self::for_setup_root(
            &crate::engine::image_prep::image_setup_root(session),
            &session.effective_config(),
        )?;
        Ok(if session.lease_images().is_some() {
            inputs.pinned()
        } else {
            inputs
        })
    }

    fn project_tag(&self) -> String {
        match &self.setup_root {
            Some(root) => crate::data::image_tags::setup_project_image_tag(root),
            None => project_image_tag(&self.git_root),
        }
    }

    fn agent_tag(&self, agent: &str) -> String {
        match &self.setup_root {
            Some(root) => crate::data::image_tags::setup_agent_image_tag(root, agent),
            None => agent_image_tag(&self.git_root, agent),
        }
    }

    pub fn at(
        image_root: &Path,
        project_dockerfile: &Path,
        env: &EnvSnapshot,
    ) -> Result<Self, EngineError> {
        Ok(Self {
            git_root: image_root.to_path_buf(),
            project_dockerfile: project_dockerfile.to_path_buf(),
            env: env.clone(),
            data_home: crate::data::fs::data_paths::data_home(env)?.into(),
            setup_root: None,
            confine_recipes: false,
            pin_identity: false,
        })
    }

    /// These inputs with recipes read as agent-writable setup: bounded,
    /// regular files, never through a link (a worker lease's checkout).
    pub(crate) fn confined(mut self) -> Self {
        self.confine_recipes = true;
        self
    }

    /// These inputs for a run that pins the identity of its images: an
    /// installed image that cannot be inspected fails the pass.
    pub(crate) fn pinned(mut self) -> Self {
        self.pin_identity = true;
        self
    }

    /// Whether an installed image that cannot be inspected fails the pass
    /// with [`EngineError::ImageUnverifiable`] instead of being kept with a
    /// warning: a project-owned setup root (F02) or a pinned run. A
    /// repository keeps the WI 0163 warn-and-keep rule.
    pub(crate) fn fails_closed(&self) -> bool {
        self.setup_root.is_some() || self.pin_identity
    }

    /// Whether recipes are read bounded, as regular files, without
    /// following a link.
    fn confines_recipes(&self) -> bool {
        self.setup_root.is_some() || self.confine_recipes
    }

    /// The `dev.awman.repo` label of these images. Asks Git for the origin
    /// remote: call it on the blocking pool.
    pub(crate) fn repo_key(&self) -> crate::data::image_inputs::RepoKey {
        match &self.setup_root {
            Some(root) => crate::engine::image_prep::setup_repo_key(root, &self.env),
            None => crate::engine::image_prep::repo_key(&self.git_root, &self.env),
        }
    }

    /// The inputs of awman's default project recipe in this root, which an
    /// installed base is compared with when the root has no recipe, read
    /// through [`Self::recipes`] as a recipe is. Reads the build context:
    /// call it on the blocking pool.
    pub(crate) fn default_project_inputs(&self) -> Result<InputsHash, EngineError> {
        Ok(self
            .recipes()
            .default_project(&self.project_dockerfile)?
            .1
            .hash)
    }

    /// The build-lease store and the `dev.awman.repo` label of these
    /// images. Reads the Docker context configuration and asks Git for the
    /// origin remote: call it on the blocking pool.
    pub(crate) fn build_identity(
        &self,
        runtime: &dyn AgentRuntimeEngine,
    ) -> (BuildStoreKey, crate::data::image_inputs::RepoKey) {
        (runtime_build_store(runtime, &self.env), self.repo_key())
    }

    /// Read the project recipe once, hash exactly those bytes and stage a
    /// private copy of them for the build, so what is built is what the
    /// inputs label records (security review M8/M9). `Ok(None)` when there
    /// is no recipe. File I/O: call it on the blocking pool.
    pub(crate) fn stage_project(
        &self,
        tag: &str,
        no_cache: bool,
    ) -> Result<Option<StagedBuild>, EngineError> {
        match self.recipes().read_project(&self.project_dockerfile)? {
            Some(read) => self.stage_project_recipe(read, tag, no_cache).map(Some),
            None => Ok(None),
        }
    }

    /// Stage awman's default project recipe, as
    /// [`Self::default_project_inputs`] hashes it, for a build of `tag` in
    /// this root (a root without its own recipe, such as a worker lease's
    /// checkout). File I/O: call it on the blocking pool.
    pub(crate) fn stage_default_project(
        &self,
        tag: &str,
        no_cache: bool,
    ) -> Result<StagedBuild, EngineError> {
        let read = self.recipes().default_project(&self.project_dockerfile)?;
        self.stage_project_recipe(read, tag, no_cache)
    }

    /// Stage a project recipe read (or provided) through [`Self::recipes`]
    /// with the inputs it hashes as.
    fn stage_project_recipe(
        &self,
        (recipe, inputs): (Recipe, crate::data::image_inputs::ProjectInputs),
        tag: &str,
        no_cache: bool,
    ) -> Result<StagedBuild, EngineError> {
        let staged = StagedProjectRecipe::stage(&self.data_home, &recipe, inputs)?;
        let request = self.staged_request(
            tag,
            &self.project_dockerfile,
            staged.file.path(),
            &recipe.context,
            no_cache,
        )?;
        Ok(StagedBuild {
            request,
            inputs: staged.hash.clone(),
            unresolved: staged.unresolved.clone(),
            _recipe: StagedCopy::Project { _copy: staged },
        })
    }

    /// The one reader of these images' recipes: confined (never through a
    /// link in any component) for a project-owned setup root or a worker
    /// lease's checkout; for a repository a link is followed only to a
    /// regular file inside the root. Both are bounded and never open a FIFO.
    /// Previews, hashes and staged builds all read through it.
    pub fn recipes(&self) -> RecipeReader {
        RecipeReader {
            root: self.git_root.clone(),
            confined: self.confines_recipes(),
        }
    }

    /// `agent`'s recipe and its ignore policies, read once through
    /// [`Self::recipes`]. `Ok(None)` when there is no recipe. File I/O: call
    /// it on the blocking pool.
    pub(crate) fn read_agent_recipe(&self, agent: &str) -> Result<Option<Recipe>, EngineError> {
        self.recipes().read_recipe(&self.agent_dockerfile(agent))
    }

    /// The inputs hash of the project recipe, read through
    /// [`Self::recipes`] exactly as [`Self::stage_project`] reads it.
    /// `Ok(None)` when there is no recipe. File I/O: call it on the
    /// blocking pool.
    pub(crate) fn project_inputs(&self) -> Result<Option<InputsHash>, EngineError> {
        Ok(self
            .recipes()
            .read_project(&self.project_dockerfile)?
            .map(|(_, inputs)| inputs.hash))
    }

    /// `agent`'s recipe path in these images' root.
    pub(crate) fn agent_dockerfile(&self, agent: &str) -> PathBuf {
        RepoDockerfilePaths::new(&self.git_root).agent_dockerfile(agent)
    }

    /// The inputs hash of `agent`'s image built from `recipe` on the project
    /// image `project_id`: its bytes, its ignore policies as read with it,
    /// and the files its `COPY`/`ADD` sources name. Reads those files: call
    /// it on the blocking pool.
    pub(crate) fn agent_inputs(
        &self,
        agent: &str,
        recipe: &Recipe,
        project_id: &str,
    ) -> InputsHash {
        crate::data::image_inputs::agent_inputs_hash_with(
            &recipe.bytes,
            project_id,
            &recipe.build_context(),
            &format!(".awman/Dockerfile.{agent}"),
            &recipe.ignores,
        )
    }

    /// Stage `recipe` (as [`Self::read_agent_recipe`] returned it and
    /// [`Self::agent_inputs`] hashed it as `inputs`) for a build of `tag`,
    /// with its `FROM` pinned to `base` (BuildKit cannot use a local image ID
    /// there). File I/O: call it on the blocking pool.
    pub(crate) fn stage_agent(
        &self,
        agent: &str,
        tag: &str,
        recipe: &Recipe,
        base: &str,
        inputs: InputsHash,
        no_cache: bool,
    ) -> Result<StagedBuild, EngineError> {
        let dockerfile = self.agent_dockerfile(agent);
        let pinned = PinnedRecipe::stage(
            &self.data_home.join("image-recipes"),
            &dockerfile,
            recipe,
            base,
        )?;
        let request =
            self.staged_request(tag, &dockerfile, pinned.path(), &recipe.context, no_cache)?;
        Ok(StagedBuild {
            request,
            inputs,
            unresolved: Vec::new(),
            _recipe: StagedCopy::Agent { _copy: pinned },
        })
    }

    /// A runtime build of `tag` from `dockerfile`'s staged copy `staged`,
    /// sent `context`: the root the recipe was read and hashed in
    /// ([`Recipe::context`]), so the builder copies from the context the
    /// inputs label describes. A project-owned root's context is its
    /// project folder exactly ([`BuildRequest::for_setup_root`]).
    fn staged_request(
        &self,
        tag: &str,
        dockerfile: &Path,
        staged: &Path,
        context: &Path,
        no_cache: bool,
    ) -> Result<BuildRequest, EngineError> {
        let mut request = match &self.setup_root {
            Some(root) => BuildRequest::for_setup_root(tag, dockerfile, root, no_cache)?,
            None => BuildRequest::runtime(tag, dockerfile, context, no_cache),
        };
        request.use_staged_recipe(staged);
        Ok(request)
    }
}

/// A build whose recipe was read once and staged privately: the request
/// builds only the staged copy, and `inputs` is the hash of those bytes.
/// The copy is removed when this is dropped, so keep it alive until the
/// build finishes.
pub(crate) struct StagedBuild {
    pub request: BuildRequest,
    pub inputs: InputsHash,
    /// `COPY`/`ADD` sources of a project recipe its hash could not cover
    /// (empty for an agent build).
    pub unresolved: Vec<crate::data::image_inputs::UnresolvedSource>,
    _recipe: StagedCopy,
}

impl StagedBuild {
    /// A test build of `request`, labelled `inputs`, with no staged copy:
    /// the caller owns whatever file `request` names.
    #[cfg(test)]
    pub(crate) fn unstaged(request: BuildRequest, inputs: InputsHash) -> Self {
        Self {
            request,
            inputs,
            unresolved: Vec::new(),
            _recipe: StagedCopy::Unstaged,
        }
    }

    /// The build specification for this staged build: the only way an
    /// [`ImageBuildSpec`] is made.
    pub(crate) fn spec(
        &self,
        store: &BuildStoreKey,
        repo: &crate::data::image_inputs::RepoKey,
        force: bool,
    ) -> ImageBuildSpec {
        ImageBuildSpec::staged(self, store, repo, force)
    }
}

/// The private recipe copy a [`StagedBuild`] keeps alive.
enum StagedCopy {
    Project {
        _copy: StagedProjectRecipe,
    },
    Agent {
        _copy: PinnedRecipe,
    },
    /// A test build whose recipe the caller keeps.
    #[cfg(test)]
    Unstaged,
}

/// What a freshness pass does with an image that is not installed at all.
///
/// Whether an installed image whose metadata cannot be read fails the pass
/// is not a mode: it follows from the inputs (a project-owned setup root
/// or a pinned run fails closed with [`EngineError::ImageUnverifiable`] in
/// every mode; a repository keeps the image with a warning).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MissingImages {
    /// Leave it to the caller's own missing-image path (the WI 0163 refresh).
    Skip,
    /// Build it under the same lease and labels as a refresh. There is no
    /// installed image to fall back to, so a failed build is an error.
    Build,
    /// Build a missing image as [`Self::Build`] does, but keep every
    /// installed image as it is: the caller already ran one refresh pass
    /// for its whole agent pool (a workflow or squad step), so a failed
    /// refresh is not attempted again per agent.
    BuildMissingOnly,
}

impl MissingImages {
    /// Whether a missing image is built (and its failure is an error).
    fn builds(self) -> bool {
        !matches!(self, Self::Skip)
    }
}

/// What one refresh did. Warnings have already been reported to the sink.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct StaleImageRefresh {
    /// Tags rebuilt by this call (a concurrent caller's build is not listed).
    pub rebuilt: Vec<String>,
    /// Failed rebuilds; the previous image was kept for each.
    pub warnings: Vec<ImageStaleWarning>,
}

/// Rebuild the session's stale project image and the stale images of
/// `agents`. Missing images and missing Dockerfiles are left untouched.
/// See the module docs.
///
/// Errors are reserved for failures that are not a build of a stale image
/// (for example a build lease that cannot be taken); a failed rebuild is a
/// warning in the returned value.
pub async fn refresh_stale_images<S>(
    runtime: Arc<dyn AgentRuntimeEngine>,
    inputs: &SessionImageInputs,
    agents: &[String],
    sink: &mut S,
) -> Result<StaleImageRefresh, EngineError>
where
    S: ImagePreparationSink + ?Sized,
{
    prepare_session_images(runtime, inputs, agents, MissingImages::Skip, sink).await
}

/// [`refresh_stale_images`], optionally also building images that are not
/// installed ([`MissingImages::Build`]). One decision rule for every image:
/// a label matching the inputs is reused, a stale or unlabeled image is
/// rebuilt with the warn-and-keep fallback, and a missing one is built (or
/// skipped). The project image is decided before the agents, whose hash
/// covers the project image id actually installed afterwards, so a changed
/// base refreshes every dependent agent and an unchanged one reuses them.
///
/// Every recipe is read once, hashed, and built from a private staged copy
/// of exactly those bytes. Every file read, image lookup and build runs on
/// the blocking pool.
pub async fn prepare_session_images<S>(
    runtime: Arc<dyn AgentRuntimeEngine>,
    inputs: &SessionImageInputs,
    agents: &[String],
    missing: MissingImages,
    sink: &mut S,
) -> Result<StaleImageRefresh, EngineError>
where
    S: ImagePreparationSink + ?Sized,
{
    let cancel = tokio_util::sync::CancellationToken::new();
    prepare_session_images_until(runtime, inputs, agents, missing, &cancel, sink).await
}

/// [`prepare_session_images`] that stops its builds when the invocation's
/// `cancel` fires, failing with [`EngineError::ImageAcquisitionCancelled`].
pub async fn prepare_session_images_until<S>(
    runtime: Arc<dyn AgentRuntimeEngine>,
    inputs: &SessionImageInputs,
    agents: &[String],
    missing: MissingImages,
    cancel: &tokio_util::sync::CancellationToken,
    sink: &mut S,
) -> Result<StaleImageRefresh, EngineError>
where
    S: ImagePreparationSink + ?Sized,
{
    let mut refresh = StaleImageRefresh::default();
    if runtime.capabilities().image_acquisition != ImageAcquisition::Build {
        return Ok(refresh);
    }
    let fails_closed = inputs.fails_closed();
    // Each uninspectable image is reported once per pass.
    let mut warned = std::collections::HashSet::new();
    let preparer = AgentImagePreparer::for_runtime(
        runtime.clone(),
        inputs.data_home.clone(),
        ImageBuildContext {
            git_root: inputs.git_root.clone(),
            project_dockerfile: inputs.project_dockerfile.clone(),
            default_agent: String::new(),
        },
    );
    let preparer = match &inputs.setup_root {
        Some(root) => preparer.with_setup_root(root.clone()),
        None => preparer,
    }
    .with_cancel(cancel);
    let (store, repo) = {
        let (inputs, runtime) = (inputs.clone(), runtime.clone());
        preparer
            .blocking(move || inputs.build_identity(runtime.as_ref()))
            .await?
    };

    // Project image first: every agent image is layered on it and keyed on
    // its id.
    let project_tag = inputs.project_tag();
    let staged = {
        let (inputs, tag) = (inputs.clone(), project_tag.clone());
        preparer
            .blocking(move || inputs.stage_project(&tag, false))
            .await??
    };
    match staged {
        Some(staged) => {
            if let Some(installed) = image_decision(
                &preparer,
                &runtime,
                &project_tag,
                &staged.inputs,
                (missing, fails_closed),
                &mut warned,
                sink,
            )
            .await?
            {
                rebuild(
                    &preparer,
                    staged.spec(&store, &repo, false),
                    StaleTarget {
                        kind: StaleImageKind::Project,
                        agent: None,
                        installed,
                    },
                    &mut refresh,
                    sink,
                )
                .await?;
            }
        }
        // Without a recipe an installed project image is used as it is; a
        // missing one cannot be built.
        None if missing.builds() && !is_installed(&preparer, &runtime, &project_tag).await? => {
            return Err(EngineError::ProjectDockerfileMissing {
                path: inputs.project_dockerfile.clone(),
                tag: project_tag,
            });
        }
        None => {}
    }

    for agent in agents {
        let recipe = {
            let (inputs, agent) = (inputs.clone(), agent.clone());
            preparer
                .blocking(move || inputs.read_agent_recipe(&agent))
                .await??
        };
        let Some(recipe) = recipe else {
            continue;
        };
        // Keep the parent tag fixed while inspecting it and building its
        // dependent agent image. BuildKit cannot use a local image ID in FROM.
        let _project_lease = preparer
            .build_lock(
                store.clone(),
                AgentImagePreparer::normalize_build_reference(&project_tag),
                sink,
            )
            .await?;
        // The project image actually installed now: rebuilt above, or the
        // previous one kept after a failed rebuild. Without one (a skipped
        // missing image) no agent image can be hashed; the caller's own
        // missing-image path handles it.
        let tag = inputs.agent_tag(agent);
        let project_id = match inspect(&preparer, &runtime, &project_tag).await? {
            Ok(Some(image)) => image.id,
            Ok(None) => break,
            Err(error) if fails_closed => return Err(unverifiable(&project_tag, error)),
            // A repository keeps an installed agent image it cannot check
            // against an unreadable base (WI 0163). A missing one that must
            // be built cannot be: its inputs hash covers the base's id.
            Err(error) => {
                if missing.builds() && !is_installed(&preparer, &runtime, &tag).await? {
                    return Err(unverifiable(&project_tag, error));
                }
                skip_unreadable(&mut warned, &project_tag, &error, sink);
                continue;
            }
        };
        let (recipe, expected) = {
            let (inputs, agent) = (inputs.clone(), agent.clone());
            preparer
                .blocking(move || {
                    let expected = inputs.agent_inputs(&agent, &recipe, &project_id);
                    (recipe, expected)
                })
                .await?
        };
        let Some(installed) = image_decision(
            &preparer,
            &runtime,
            &tag,
            &expected,
            (missing, fails_closed),
            &mut warned,
            sink,
        )
        .await?
        else {
            continue;
        };
        let staged = {
            let (inputs, agent, tag, base) = (
                inputs.clone(),
                agent.clone(),
                tag.clone(),
                project_tag.clone(),
            );
            preparer
                .blocking(move || inputs.stage_agent(&agent, &tag, &recipe, &base, expected, false))
                .await??
        };
        rebuild(
            &preparer,
            staged.spec(&store, &repo, false),
            StaleTarget {
                kind: StaleImageKind::Agent,
                agent: Some(agent.clone()),
                installed,
            },
            &mut refresh,
            sink,
        )
        .await?;
    }
    Ok(refresh)
}

/// The installed image under `tag`, looked up on the blocking pool. The
/// outer error is the blocking pool's; the inner one the runtime's.
pub(crate) async fn inspect(
    preparer: &AgentImagePreparer,
    runtime: &Arc<dyn AgentRuntimeEngine>,
    tag: &str,
) -> Result<Result<Option<ImageMetadata>, EngineError>, EngineError> {
    let (runtime, tag) = (runtime.clone(), tag.to_string());
    preparer.blocking(move || runtime.inspect_image(&tag)).await
}

/// Whether `tag` is installed, looked up on the blocking pool.
async fn exists(
    preparer: &AgentImagePreparer,
    runtime: &Arc<dyn AgentRuntimeEngine>,
    tag: &str,
) -> Result<Result<bool, EngineError>, EngineError> {
    let (runtime, tag) = (runtime.clone(), tag.to_string());
    preparer.blocking(move || runtime.image_exists(&tag)).await
}

/// A project base recipe read once and copied privately (M8/M9), with its
/// effective ignore policy beside the copy.
struct StagedProjectRecipe {
    file: tempfile::NamedTempFile,
    _ignore: PinnedIgnore,
    hash: InputsHash,
    unresolved: Vec<crate::data::image_inputs::UnresolvedSource>,
}

/// Largest recipe or recipe ignore file read from a root, and largest
/// downloaded agent recipe.
pub(crate) const MAX_RECIPE_BYTES: u64 = 1 << 20;

/// Most links followed while resolving one repository recipe path.
const MAX_RECIPE_LINKS: usize = 40;

/// A build recipe read once through a [`RecipeReader`], with the two ignore
/// policies read beside it (the root's `.dockerignore` and the recipe's own
/// `<recipe>.dockerignore`) and the build context root it was read in. Its
/// inputs hash covers exactly these bytes and the `COPY`/`ADD` sources under
/// `context`; its staged build is given exactly these bytes and `context`.
#[derive(Debug, Clone)]
pub(crate) struct Recipe {
    pub(crate) bytes: Vec<u8>,
    pub(crate) ignores: crate::data::image_inputs::IgnorePolicies,
    /// The root as [`RecipeReader::context_root`] resolved it: both the
    /// context the inputs hash reads and the context the build is sent.
    pub(crate) context: PathBuf,
}

impl Recipe {
    /// The build context this recipe's `COPY`/`ADD` sources are hashed
    /// from: held, no-follow reads below [`Self::context`].
    pub(crate) fn build_context(&self) -> crate::data::image_inputs::DirBuildContext {
        crate::data::image_inputs::DirBuildContext::new(&self.context)
    }
}

/// The one reader of a root's build recipes (`Dockerfile.dev` or the
/// configured `runtime.dockerfile`, `.awman/Dockerfile.<agent>`, and their
/// `.dockerignore` files). Every preview, inputs hash and staged build of
/// the root reads through it, so what is hashed is what is built.
///
/// Every file is opened through [`DirBuildContext::open_file`] (a held
/// root, no-follow on every component, reparse points refused on Windows),
/// as a regular file of at most [`MAX_RECIPE_BYTES`], never by opening a
/// FIFO or device; anything else is [`EngineError::ImageRecipeUnusable`].
/// A confined root (a project-owned setup folder, a worker lease's pulled
/// checkout) never follows a link. A repository is mounted read-write into
/// its agents' containers, so its links are agent-writable too: a link is
/// followed only when it resolves, lexically, to a path inside the root,
/// which is then opened no-follow as above.
///
/// [`DirBuildContext::open_file`]: crate::data::image_inputs::DirBuildContext::open_file
#[derive(Debug, Clone)]
pub struct RecipeReader {
    root: PathBuf,
    confined: bool,
}

impl RecipeReader {
    /// A repository's (or squad task context's) recipes: links are followed
    /// only to regular files inside the root.
    pub fn repository(root: impl Into<PathBuf>) -> Self {
        Self {
            root: root.into(),
            confined: false,
        }
    }

    /// Agent-writable recipes (a worker lease's pulled checkout), read
    /// confined.
    pub(crate) fn confined(root: impl Into<PathBuf>) -> Self {
        Self {
            root: root.into(),
            confined: true,
        }
    }

    /// The recipes of `root`: confined for a project-owned setup folder.
    pub fn for_setup_root(root: &crate::data::project::SetupRoot) -> Self {
        Self {
            root: root.path().to_path_buf(),
            confined: root.is_project_owned(),
        }
    }

    /// The root the recipes live under.
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// The recipe paths of this root.
    pub fn paths(&self) -> RepoDockerfilePaths {
        RepoDockerfilePaths::new(&self.root)
    }

    /// The build context root every read, hash and build of this root
    /// uses, resolved once per recipe. A confined root is used exactly as
    /// given: it is opened from `/` without following a link in any
    /// component. A repository root is canonicalized (a link above the
    /// checkout, such as macOS's `/tmp` or a linked workspace folder, is
    /// resolved; the checkout's ancestors are not agent-writable), so its
    /// `COPY`/`ADD` sources are read and hashed rather than left
    /// unreadable; links below it are never followed by that resolution.
    /// A repository root that does not exist is returned as given, and
    /// nothing is found under it. File I/O: call it on the blocking pool.
    pub(crate) fn context_root(&self) -> Result<PathBuf, EngineError> {
        // Windows keeps the root as given: canonicalizing there yields a
        // verbatim `\\?\` path, which is then the build context the runtime
        // CLI receives.
        if self.confined || cfg!(not(unix)) {
            return Ok(self.root.clone());
        }
        match std::fs::canonicalize(&self.root) {
            Ok(base) => Ok(base),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(self.root.clone()),
            Err(source) => Err(EngineError::ImageRecipeUnusable {
                path: self.root.clone(),
                source,
            }),
        }
    }

    /// The file at `path`, or `Ok(None)` when it does not exist. File I/O:
    /// call it on the blocking pool.
    pub(crate) fn read(&self, path: &Path) -> Result<Option<Vec<u8>>, EngineError> {
        read_in_root(&self.root, &self.context_root()?, path, !self.confined)
    }

    /// The recipe at `path` and both of its ignore policies, each read
    /// once. `Ok(None)` when there is no recipe.
    pub(crate) fn read_recipe(&self, path: &Path) -> Result<Option<Recipe>, EngineError> {
        let context = self.context_root()?;
        match read_in_root(&self.root, &context, path, !self.confined)? {
            Some(bytes) => self.recipe_in(context, path, bytes).map(Some),
            None => Ok(None),
        }
    }

    /// `bytes` (the recipe at `path`, read or about to be written) with
    /// both of its ignore policies read through this reader.
    pub(crate) fn with_ignores(&self, path: &Path, bytes: Vec<u8>) -> Result<Recipe, EngineError> {
        self.recipe_in(self.context_root()?, path, bytes)
    }

    /// `bytes` as the recipe at `path` in the resolved root `context`, with
    /// both ignore policies read there.
    fn recipe_in(
        &self,
        context: PathBuf,
        path: &Path,
        bytes: Vec<u8>,
    ) -> Result<Recipe, EngineError> {
        let mut recipe_ignore = path.as_os_str().to_owned();
        recipe_ignore.push(".dockerignore");
        let read = |path: &Path| read_in_root(&self.root, &context, path, !self.confined);
        let ignores = crate::data::image_inputs::IgnorePolicies {
            root: read(&self.root.join(".dockerignore"))?,
            recipe: read(Path::new(&recipe_ignore))?,
        };
        Ok(Recipe {
            bytes,
            ignores,
            context,
        })
    }

    /// The project recipe at `dockerfile`, read once, and the inputs of a
    /// build of exactly those bytes and ignore policies. `Ok(None)` when
    /// there is no recipe.
    pub(crate) fn read_project(
        &self,
        dockerfile: &Path,
    ) -> Result<Option<(Recipe, crate::data::image_inputs::ProjectInputs)>, EngineError> {
        let Some(recipe) = self.read_recipe(dockerfile)? else {
            return Ok(None);
        };
        let inputs = self.project_inputs_of(&recipe, dockerfile);
        Ok(Some((recipe, inputs)))
    }

    /// awman's default project recipe as a build of it at `dockerfile`
    /// (where this root has none) would use it, with this root's ignore
    /// policies read through this reader, and the inputs of that build. A
    /// root without its own recipe is compared with, and built from, this.
    pub(crate) fn default_project(
        &self,
        dockerfile: &Path,
    ) -> Result<(Recipe, crate::data::image_inputs::ProjectInputs), EngineError> {
        let recipe = self.with_ignores(
            dockerfile,
            crate::data::templates::project_dockerfile_dev()
                .as_bytes()
                .to_vec(),
        )?;
        let mut inputs = self.project_inputs_of(&recipe, dockerfile);
        inputs.dockerfile_present = false;
        Ok((recipe, inputs))
    }

    /// The inputs of a project build of `recipe` (the recipe at
    /// `dockerfile`): its bytes, its ignore policies as read, and the
    /// sources it copies from its own context root.
    fn project_inputs_of(
        &self,
        recipe: &Recipe,
        dockerfile: &Path,
    ) -> crate::data::image_inputs::ProjectInputs {
        let relative = dockerfile
            .strip_prefix(&self.root)
            .or_else(|_| dockerfile.strip_prefix(&recipe.context))
            .unwrap_or(dockerfile);
        crate::data::image_inputs::project_inputs_with(
            Some(&recipe.bytes),
            &recipe.build_context(),
            &relative.to_string_lossy(),
            &recipe.ignores,
        )
    }
}

/// Read `path` inside `root` through [`DirBuildContext::open_file`]: a held
/// root, every component opened no-follow (and reparse-safe on Windows), a
/// regular file only, at most [`MAX_RECIPE_BYTES`]. `Ok(None)` only when
/// nothing is there; a path outside `root`, a special file, and a link
/// (unless `follow_in_root` and it resolves inside `root`) are refused with
/// [`EngineError::ImageRecipeUnusable`].
///
/// `base` is `root` as [`RecipeReader::context_root`] resolved it: the held
/// root is opened there. With `follow_in_root` (a repository) that is the
/// canonical root, and links below it are resolved lexically
/// ([`resolve_in_root`]); the resolved path is then opened no-follow, so a
/// link swapped in after resolution is refused rather than followed.
///
/// [`DirBuildContext::open_file`]: crate::data::image_inputs::DirBuildContext::open_file
fn read_in_root(
    root: &Path,
    base: &Path,
    path: &Path,
    follow_in_root: bool,
) -> Result<Option<Vec<u8>>, EngineError> {
    use std::io::{Error, ErrorKind, Read};
    let unusable = |source: Error| EngineError::ImageRecipeUnusable {
        path: path.to_path_buf(),
        source,
    };
    let outside = || {
        unusable(Error::new(
            ErrorKind::InvalidInput,
            format!("it is not inside its root {}", root.display()),
        ))
    };
    let relative = path
        .strip_prefix(root)
        .or_else(|_| path.strip_prefix(base))
        .map_err(|_| outside())?;
    let parts = if follow_in_root {
        match resolve_in_root(base, root, relative).map_err(unusable)? {
            Some(parts) => parts,
            None => return Ok(None),
        }
    } else {
        relative
            .components()
            .map(|part| match part {
                std::path::Component::Normal(name) => name.to_str().map(str::to_string),
                _ => None,
            })
            .collect::<Option<Vec<_>>>()
            .ok_or_else(outside)?
    };
    if parts.is_empty() {
        return Err(outside());
    }
    let rel = parts.join("/");
    let file = match crate::data::image_inputs::DirBuildContext::new(base).open_file(&rel) {
        Ok(file) => file,
        // The no-follow open reports a link or a special file as its last
        // component as missing (and a directory as refused); tell those from
        // an absent recipe without following or opening anything.
        Err(error) => {
            let not_regular = || {
                unusable(Error::new(
                    ErrorKind::InvalidInput,
                    "it must be a regular file inside its root, not a link out of it, a \
                     directory or a special file",
                ))
            };
            return match std::fs::symlink_metadata(base.join(&rel)) {
                Err(missing) if missing.kind() == ErrorKind::NotFound => {
                    if error.kind() == ErrorKind::NotFound {
                        Ok(None)
                    } else {
                        Err(unusable(error))
                    }
                }
                Ok(meta) if !meta.is_file() => Err(not_regular()),
                _ if error.kind() == ErrorKind::NotFound => Err(not_regular()),
                _ => Err(unusable(error)),
            };
        }
    };
    let too_large = || {
        unusable(Error::new(
            ErrorKind::FileTooLarge,
            format!("it is larger than {MAX_RECIPE_BYTES} bytes"),
        ))
    };
    if file.metadata().map_err(unusable)?.len() > MAX_RECIPE_BYTES {
        return Err(too_large());
    }
    let mut bytes = Vec::new();
    file.take(MAX_RECIPE_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(unusable)?;
    if bytes.len() as u64 > MAX_RECIPE_BYTES {
        return Err(too_large());
    }
    Ok(Some(bytes))
}

/// Resolve `relative` below the canonical root `base` (also known as
/// `alias`, the root as configured), following each link lexically: a
/// relative target from the link's directory, an absolute one only when it
/// names a path below the root. `..` never climbs above the root. Returns
/// the link-free components, or `Ok(None)` when a component does not exist.
/// A target outside the root, a non-UTF-8 name or more than
/// [`MAX_RECIPE_LINKS`] links is an error. Nothing is opened: the caller
/// opens the result no-follow.
fn resolve_in_root(
    base: &Path,
    alias: &Path,
    relative: &Path,
) -> std::io::Result<Option<Vec<String>>> {
    use std::collections::VecDeque;
    use std::io::{Error, ErrorKind};
    use std::path::Component;
    let outside = || {
        Error::new(
            ErrorKind::InvalidInput,
            "it is, or links to, a path outside its root",
        )
    };
    fn push_components(pending: &mut VecDeque<String>, path: &Path) -> std::io::Result<()> {
        let mut parts = Vec::new();
        for part in path.components() {
            match part {
                Component::Normal(name) => parts.push(
                    name.to_str()
                        .ok_or_else(|| Error::new(ErrorKind::InvalidInput, "non-UTF-8 name"))?
                        .to_string(),
                ),
                Component::ParentDir => parts.push("..".into()),
                Component::CurDir => {}
                Component::RootDir | Component::Prefix(_) => {
                    return Err(Error::new(ErrorKind::InvalidInput, "absolute link target"))
                }
            }
        }
        for part in parts.into_iter().rev() {
            pending.push_front(part);
        }
        Ok(())
    }
    let mut pending = VecDeque::new();
    push_components(&mut pending, relative)?;
    let mut resolved: Vec<String> = Vec::new();
    let mut links = 0usize;
    while let Some(part) = pending.pop_front() {
        if part == ".." {
            resolved.pop().ok_or_else(outside)?;
            continue;
        }
        resolved.push(part);
        let at = resolved.iter().fold(base.to_path_buf(), |at, p| at.join(p));
        let meta = match std::fs::symlink_metadata(&at) {
            Ok(meta) => meta,
            Err(error)
                if matches!(error.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory) =>
            {
                return Ok(None)
            }
            Err(error) => return Err(error),
        };
        if !meta.file_type().is_symlink() {
            continue;
        }
        links += 1;
        if links > MAX_RECIPE_LINKS {
            return Err(Error::new(ErrorKind::InvalidInput, "too many links"));
        }
        let target = std::fs::read_link(&at)?;
        resolved.pop();
        if target.is_absolute() {
            let inside = target
                .strip_prefix(base)
                .or_else(|_| target.strip_prefix(alias))
                .map_err(|_| outside())?;
            resolved.clear();
            push_components(&mut pending, inside)?;
        } else {
            push_components(&mut pending, &target)?;
        }
    }
    Ok(Some(resolved))
}

/// Write `policy` as `<staged>.dockerignore`, beside a staged recipe: the
/// recipe-specific ignore file takes precedence over the context root's, so
/// the builder applies exactly these bytes and never reads a live ignore
/// file. Written even when empty.
fn stage_ignore(staged: &Path, policy: &[u8]) -> Result<PinnedIgnore, EngineError> {
    let mut target = staged.as_os_str().to_owned();
    target.push(".dockerignore");
    let target = PathBuf::from(target);
    std::fs::write(&target, policy).map_err(|e| EngineError::io(&target, e))?;
    Ok(PinnedIgnore(target))
}

impl StagedProjectRecipe {
    /// Copy `recipe` (read once through a [`RecipeReader`] and hashed as
    /// `inputs`) privately under `data_home`, with its effective ignore
    /// policy beside the copy.
    fn stage(
        data_home: &Path,
        recipe: &Recipe,
        inputs: crate::data::image_inputs::ProjectInputs,
    ) -> Result<Self, EngineError> {
        let crate::data::image_inputs::ProjectInputs {
            hash, unresolved, ..
        } = inputs;
        let staging = data_home.join("image-recipes");
        crate::data::fs::private_files::create_private_dir(&staging)?;
        let file =
            tempfile::NamedTempFile::new_in(&staging).map_err(|e| EngineError::io(&staging, e))?;
        std::fs::write(file.path(), &recipe.bytes).map_err(|e| EngineError::io(file.path(), e))?;
        let ignore = stage_ignore(file.path(), recipe.ignores.effective())?;
        Ok(Self {
            file,
            _ignore: ignore,
            hash,
            unresolved,
        })
    }
}

/// Removes a staged recipe's ignore file when the build is done.
struct PinnedIgnore(std::path::PathBuf);

impl Drop for PinnedIgnore {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

/// A build copy of an agent recipe with its `FROM` bound to the project base
/// tag (BuildKit cannot resolve a local image ID there), staged privately
/// under `staging`, with the recipe's effective ignore policy (as read with
/// it) beside the copy. Both files are removed on drop.
pub(crate) struct PinnedRecipe {
    file: tempfile::NamedTempFile,
    _ignore: PinnedIgnore,
}

impl PinnedRecipe {
    /// Pin `recipe`, the recipe at `dockerfile`, to `base`.
    pub(crate) fn stage(
        staging: &Path,
        dockerfile: &Path,
        recipe: &Recipe,
        base: &str,
    ) -> Result<Self, EngineError> {
        let text = crate::data::image_inputs::bind_project_base(&recipe.bytes, base, base)
            .map_err(|reason| EngineError::ImageRecipeUnusable {
                path: dockerfile.to_path_buf(),
                source: std::io::Error::new(std::io::ErrorKind::InvalidData, reason),
            })?;
        crate::data::fs::private_files::create_private_dir(staging)?;
        let file =
            tempfile::NamedTempFile::new_in(staging).map_err(|e| EngineError::io(staging, e))?;
        std::fs::write(file.path(), text).map_err(|e| EngineError::io(file.path(), e))?;
        let ignore = stage_ignore(file.path(), recipe.ignores.effective())?;
        Ok(Self {
            file,
            _ignore: ignore,
        })
    }

    /// The pinned copy to build.
    pub(crate) fn path(&self) -> &Path {
        self.file.path()
    }
}

/// The build-lease key for a build into the runtime's own image store, so
/// concurrent session setups against one store share a single build.
pub fn runtime_build_store(runtime: &dyn AgentRuntimeEngine, env: &EnvSnapshot) -> BuildStoreKey {
    crate::engine::image_prep::freshness::runtime_store_key(runtime, env).unwrap_or_else(|_| {
        BuildStoreKey::Docker {
            endpoint: runtime.runtime_name().to_string(),
        }
    })
}

struct StaleTarget {
    kind: StaleImageKind,
    agent: Option<String>,
    installed: Installed,
}

/// What is installed under a tag that is about to be built.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Installed {
    /// A stale or unlabeled image (its inputs label, if any) that a failed
    /// rebuild keeps.
    Kept(Option<String>),
    /// Nothing: a failed build has no image to fall back to.
    Nothing,
}

/// What is installed under a tag, against the inputs it should carry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum InstalledImage {
    Missing,
    /// Its inputs label matches.
    Fresh,
    /// Installed with another inputs label (carried here).
    Stale(String),
    /// Installed without an inputs label (built by an older awman).
    Unlabelled,
}

impl InstalledImage {
    /// The installed inputs label a failed rebuild keeps, when the image is
    /// stale or unlabeled.
    pub(crate) fn outdated(&self) -> Option<Option<String>> {
        match self {
            Self::Stale(label) => Some(Some(label.clone())),
            Self::Unlabelled => Some(None),
            _ => None,
        }
    }
}

/// Look up what is installed under `tag` on the blocking pool. Only a
/// runtime that builds its own images asks, and every such runtime reports
/// image metadata, so any failed lookup (including a typed refusal from a
/// wrapper that did not forward `inspect_image`) fails closed with
/// [`EngineError::ImageUnverifiable`]: an unreadable image is neither
/// absent nor safely reusable.
pub(crate) async fn installed_image(
    preparer: &AgentImagePreparer,
    runtime: &Arc<dyn AgentRuntimeEngine>,
    tag: &str,
    expected: &InputsHash,
) -> Result<InstalledImage, EngineError> {
    let image = inspect(preparer, runtime, tag)
        .await?
        .map_err(|source| unverifiable(tag, source))?;
    Ok(match ImageFreshness::from_image(image, expected) {
        ImageFreshness::Missing => InstalledImage::Missing,
        ImageFreshness::Fresh(_) => InstalledImage::Fresh,
        ImageFreshness::Stale(image) => {
            InstalledImage::Stale(image.labels.get(INPUTS_LABEL).cloned().unwrap_or_default())
        }
        ImageFreshness::Unlabelled(_) => InstalledImage::Unlabelled,
    })
}

/// Say why an outdated installed `image` is about to be rebuilt.
pub(crate) fn announce_rebuild<S: ImagePreparationSink + ?Sized>(
    tag: &str,
    image: &InstalledImage,
    sink: &mut S,
) {
    let text = match image {
        InstalledImage::Stale(_) => {
            format!("Image {tag} is out of date with its Dockerfile; rebuilding…")
        }
        InstalledImage::Unlabelled => {
            format!("Image {tag} has no inputs label (built by an older awman); rebuilding…")
        }
        _ => return,
    };
    sink.write_message(UserMessage {
        level: MessageLevel::Info,
        text,
    });
}

/// `Some(what is installed)` when `tag` must be built: stale or unlabeled
/// (unless the caller keeps installed images), or missing when the caller
/// builds missing images. `None` reuses (or skips) it. An installed image
/// whose metadata cannot be read fails the pass when `fails_closed`, in
/// every mode; otherwise it is reused with a warning.
async fn image_decision<S: ImagePreparationSink + ?Sized>(
    preparer: &AgentImagePreparer,
    runtime: &Arc<dyn AgentRuntimeEngine>,
    tag: &str,
    expected: &InputsHash,
    (missing, fails_closed): (MissingImages, bool),
    warned: &mut std::collections::HashSet<String>,
    sink: &mut S,
) -> Result<Option<Installed>, EngineError> {
    if missing == MissingImages::BuildMissingOnly && !fails_closed {
        let present = is_installed(preparer, runtime, tag).await?;
        return Ok((!present).then_some(Installed::Nothing));
    }
    let image = match installed_image(preparer, runtime, tag, expected).await {
        Ok(image) => image,
        Err(EngineError::ImageUnverifiable { source, .. }) if !fails_closed => {
            if missing.builds() && !is_installed(preparer, runtime, tag).await? {
                return Ok(Some(Installed::Nothing));
            }
            skip_unreadable(warned, tag, &source, sink);
            return Ok(None);
        }
        Err(error) => return Err(error),
    };
    if image == InstalledImage::Missing {
        return Ok(missing.builds().then_some(Installed::Nothing));
    }
    // A workflow or squad step keeps an installed image it could inspect:
    // its caller refreshed the pool once.
    if missing == MissingImages::BuildMissingOnly {
        return Ok(None);
    }
    let Some(installed) = image.outdated() else {
        return Ok(None);
    };
    announce_rebuild(tag, &image, sink);
    Ok(Some(Installed::Kept(installed)))
}

/// Whether `tag` is installed, asked on the blocking pool; a failed lookup
/// fails closed with [`EngineError::ImageUnverifiable`].
async fn is_installed(
    preparer: &AgentImagePreparer,
    runtime: &Arc<dyn AgentRuntimeEngine>,
    tag: &str,
) -> Result<bool, EngineError> {
    exists(preparer, runtime, tag)
        .await?
        .map_err(|source| unverifiable(tag, source))
}

use crate::engine::image_prep::freshness::unverifiable;

/// A repository's installed image that cannot be inspected is reported once
/// per pass (`warned` holds the tags already reported) and the session
/// carries on with it, as it did before labels existed (WI 0163). A
/// project-owned or pinned run never gets here.
fn skip_unreadable<S: ImagePreparationSink + ?Sized>(
    warned: &mut std::collections::HashSet<String>,
    tag: &str,
    error: &EngineError,
    sink: &mut S,
) {
    if !warned.insert(tag.to_string()) {
        return;
    }
    sink.write_message(UserMessage {
        level: MessageLevel::Warning,
        text: format!("could not check whether image {tag} is up to date: {error}"),
    });
}

/// The structured warning for a failed rebuild of an installed image that
/// is kept: `installed` is its inputs label, if any.
pub(crate) fn stale_warning(
    kind: StaleImageKind,
    agent: Option<String>,
    tag: &str,
    expected: &InputsHash,
    installed: Option<String>,
    error: &EngineError,
) -> ImageStaleWarning {
    let build = match kind {
        StaleImageKind::Project => format!("build project image {tag}"),
        StaleImageKind::Agent => format!(
            "build agent image {tag} for '{}'",
            agent.as_deref().unwrap_or_default()
        ),
    };
    ImageStaleWarning {
        build,
        image: tag.to_string(),
        kind,
        agent,
        expected_inputs: Some(expected.as_str().to_string()),
        installed_inputs: installed,
        reason: failure_reason(error),
    }
}

async fn rebuild<S: ImagePreparationSink + ?Sized>(
    preparer: &AgentImagePreparer,
    spec: ImageBuildSpec,
    target: StaleTarget,
    refresh: &mut StaleImageRefresh,
    sink: &mut S,
) -> Result<(), EngineError> {
    let tag = spec.reference().to_string();
    let expected = spec.inputs().clone();
    match preparer.build_if_needed(spec, sink).await {
        Ok(ImageBuildOutcome::Built) => {
            refresh.rebuilt.push(tag);
            Ok(())
        }
        // Another session rebuilt it while this one waited for the lease.
        Ok(ImageBuildOutcome::Reused) => Ok(()),
        // Cancellation is not a build failure to warn about.
        Err(error @ EngineError::ImageAcquisitionCancelled) => Err(error),
        Err(error) => match target.installed {
            Installed::Nothing => Err(EngineError::ImageBuildFailed {
                tag,
                agent: target.agent,
                source: Box::new(error),
            }),
            Installed::Kept(installed) => {
                let warning = stale_warning(
                    target.kind,
                    target.agent,
                    &tag,
                    &expected,
                    installed,
                    &error,
                );
                sink.report_image_stale(&warning);
                refresh.warnings.push(warning);
                Ok(())
            }
        },
    }
}

/// A single, bounded line naming why a build failed: the exit code and the
/// last line of build output when there is one. Event frontends redact it
/// again before it leaves the process.
pub(crate) fn failure_reason(error: &EngineError) -> String {
    let text = match error {
        EngineError::ImageBuildExitNonzero {
            exit_code, output, ..
        } => match output.lines().map(str::trim).rfind(|line| !line.is_empty()) {
            Some(line) => format!("exit code {exit_code}: {line}"),
            None => format!("exit code {exit_code}"),
        },
        other => crate::engine::oci::docker_engine::failure_message(other)
            .lines()
            .map(str::trim)
            .find(|line| !line.is_empty())
            .unwrap_or("build failed")
            .to_string(),
    };
    if text.chars().count() > MAX_REASON_CHARS {
        let mut cut: String = text.chars().take(MAX_REASON_CHARS - 1).collect();
        cut.push('…');
        cut
    } else {
        text
    }
}

#[cfg(test)]
mod failure_reason_tests {
    use super::*;

    #[test]
    fn build_failure_reason_is_one_bounded_line() {
        let error = EngineError::ImageBuildExitNonzero {
            tag: "t".into(),
            exit_code: 2,
            output: "step 1\nERROR: no such file\n\n".into(),
        };
        assert_eq!(failure_reason(&error), "exit code 2: ERROR: no such file");
        let long = EngineError::Other(format!("{}\nsecond", "x".repeat(400)));
        let reason = failure_reason(&long);
        assert_eq!(reason.chars().count(), MAX_REASON_CHARS);
        assert!(!reason.contains('\n'));
    }
}

#[cfg(test)]
mod project_tag_tests {
    use super::*;
    use awman_test_support::{TestCase, TestSandbox};

    #[tokio::test]
    async fn ready_and_stale_agent_builds_pin_the_local_project_image() {
        let s = TestSandbox::for_test(TestCase::component(
            "engine::agent::image_freshness::project_tag_tests::ready_and_stale_agent_builds_pin_the_local_project_image",
        ));
        let root = s.work();
        std::fs::create_dir_all(root.join(".awman")).unwrap();
        std::fs::write(root.join("Dockerfile.dev"), "FROM scratch\n").unwrap();
        let project_tag = project_image_tag(&root);
        let agent_file = root.join(".awman/Dockerfile.claude");
        std::fs::write(&agent_file, format!("FROM {project_tag}\nRUN echo first\n")).unwrap();
        let env = EnvSnapshot::from_full_env(
            s.env()
                .iter()
                .map(|(key, value)| {
                    (
                        key.to_string_lossy().into_owned(),
                        value.to_string_lossy().into_owned(),
                    )
                })
                .collect(),
        );
        let runtime = Arc::new(test_runtime::BuildRuntime::default());
        let project_inputs = crate::engine::image_prep::project_inputs_from_disk(
            &root,
            &root.join("Dockerfile.dev"),
        )
        .unwrap()
        .unwrap();
        runtime.install(&project_tag, Some(project_inputs.as_str()));
        let inputs = SessionImageInputs {
            git_root: root.clone(),
            project_dockerfile: root.join("Dockerfile.dev"),
            env,
            data_home: s.root().join("data"),
            setup_root: None,
            confine_recipes: false,
            pin_identity: false,
        };
        // A missing agent image is built from its staged, pinned recipe.
        prepare_session_images(
            runtime.clone(),
            &inputs,
            &["claude".into()],
            MissingImages::Build,
            &mut crate::engine::image_prep::contracts::Sink::default(),
        )
        .await
        .unwrap();
        assert!(runtime.recipes.lock().unwrap()[0].starts_with(&format!("FROM {project_tag}\n")));

        std::fs::write(
            &agent_file,
            format!("FROM {project_tag}\nRUN echo second\n"),
        )
        .unwrap();
        refresh_stale_images(
            runtime.clone(),
            &inputs,
            &["claude".into()],
            &mut crate::engine::image_prep::contracts::Sink::default(),
        )
        .await
        .unwrap();
        let recipes = runtime.recipes.lock().unwrap();
        assert_eq!(recipes.len(), 2);
        assert!(recipes[1].starts_with(&format!("FROM {project_tag}\n")));
        s.finish();
    }
}

/// A building runtime (Docker-like) for session-image contracts: records
/// builds, gives every build a new image id, installs the request's labels,
/// and can fail or hold a build. No daemon, no host agent.
#[cfg(test)]
pub(crate) mod test_runtime {
    use super::*;
    use crate::data::message::UserMessageSink;
    use crate::data::session::Session;
    use crate::engine::agent_runtime::{
        AgentHandle, AgentInstance, AgentStats, Capabilities, ReadyAgentOptions,
        ResolvedAgentOptions,
    };
    use std::collections::{HashMap, HashSet};
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::{Condvar, Mutex};

    #[derive(Default)]
    pub(crate) struct BuildRuntime {
        pub images: Mutex<HashMap<String, ImageMetadata>>,
        pub builds: Mutex<Vec<String>>,
        pub recipes: Mutex<Vec<String>>,
        /// The recipe path each build read.
        pub recipe_paths: Mutex<Vec<PathBuf>>,
        /// For each successful build from an installed `FROM` tag, read as
        /// the build finishes: (built tag, inputs label, id `FROM` names).
        pub parents: Mutex<Vec<(String, String, String)>>,
        /// The recipe-specific ignore policy beside each built recipe, as
        /// Docker would read it (`<recipe>.dockerignore`).
        pub recipe_ignores: Mutex<Vec<Option<String>>>,
        pub inspection_error: Mutex<Option<String>>,
        /// Tags whose metadata cannot be read.
        pub unreadable: Mutex<HashSet<String>>,
        /// Tags whose builds exit non-zero.
        pub failing: Mutex<HashSet<String>>,
        next_id: AtomicUsize,
        /// Hold every build until `release` is called.
        pub hold: AtomicBool,
        pub build_entered: tokio::sync::Notify,
        released: (Mutex<bool>, Condvar),
        /// What `<binary> --version` prints inside every image (WI 0157).
        /// `None` keeps the trait default (`Unknown`).
        pub cli_version_line: Mutex<Option<String>>,
        /// `(tag, binary)` of every in-image version probe.
        pub version_probes: Mutex<Vec<(String, String)>>,
    }

    impl BuildRuntime {
        /// Install `tag` as if an earlier awman had built it.
        pub(crate) fn install(&self, tag: &str, label: Option<&str>) -> String {
            let id = self.new_id();
            let labels = label
                .map(|value| [(INPUTS_LABEL.to_string(), value.to_string())].into())
                .unwrap_or_default();
            self.images.lock().unwrap().insert(
                tag.into(),
                ImageMetadata {
                    manifest_digest: None,
                    id: id.clone(),
                    tags: vec![tag.into()],
                    labels,
                    size_bytes: 1,
                },
            );
            id
        }
        pub(crate) fn label(&self, tag: &str) -> Option<String> {
            self.images
                .lock()
                .unwrap()
                .get(tag)
                .and_then(|image| image.labels.get(INPUTS_LABEL).cloned())
        }
        pub(crate) fn id(&self, tag: &str) -> Option<String> {
            self.images
                .lock()
                .unwrap()
                .get(tag)
                .map(|image| image.id.clone())
        }
        pub(crate) fn built(&self) -> Vec<String> {
            self.builds.lock().unwrap().clone()
        }
        pub(crate) fn fail(&self, tag: &str, failing: bool) {
            let mut set = self.failing.lock().unwrap();
            if failing {
                set.insert(tag.into());
            } else {
                set.remove(tag);
            }
        }
        pub(crate) fn release(&self) {
            *self.released.0.lock().unwrap() = true;
            self.released.1.notify_all();
        }
        fn new_id(&self) -> String {
            format!(
                "sha256:{:064x}",
                self.next_id.fetch_add(1, Ordering::SeqCst) + 1
            )
        }
    }

    impl AgentRuntimeEngine for BuildRuntime {
        fn remove_agent_checked(
            &self,
            handle: &crate::data::session::AgentHandle,
            execution: &str,
        ) -> Result<(), crate::engine::error::EngineError> {
            let _ = (handle, execution);
            Err(crate::engine::error::EngineError::NotImplemented(
                "identity-checked agent removal",
            ))
        }
        fn import_image_in(
            &self,
            request: &crate::engine::agent_runtime::ImageImportRequest,
            env: &crate::data::config::env::EnvSnapshot,
            sink: &mut dyn crate::data::message::UserMessageSink,
            cancel: &crate::engine::oci::CancelToken,
        ) -> Result<crate::engine::agent_runtime::ImportedImage, crate::engine::error::EngineError>
        {
            let _ = env;
            self.import_image_cancellable(request, sink, cancel)
        }
        fn runtime_name(&self) -> &'static str {
            "docker"
        }
        fn display_name(&self) -> &'static str {
            "test builder"
        }
        fn capabilities(&self) -> &Capabilities {
            static CAPS: Capabilities = Capabilities {
                arbitrary_host_mounts: true,
                kit_declarative: false,
                has_image_store: true,
                image_acquisition: ImageAcquisition::Build,
                per_launch_vm_settings: false,
                reports_resource_stats: false,
            };
            &CAPS
        }
        fn is_available(&self) -> bool {
            true
        }
        fn image_exists(&self, tag: &str) -> Result<bool, EngineError> {
            Ok(self.images.lock().unwrap().contains_key(tag))
        }
        fn inspect_image(&self, tag: &str) -> Result<Option<ImageMetadata>, EngineError> {
            if let Some(error) = self.inspection_error.lock().unwrap().as_ref() {
                return Err(EngineError::Other(error.clone()));
            }
            if self.unreadable.lock().unwrap().contains(tag) {
                return Err(EngineError::Other(format!("cannot read {tag}")));
            }
            Ok(self.images.lock().unwrap().get(tag).cloned())
        }
        fn image_home_dir(&self, _: &str) -> Result<Option<String>, EngineError> {
            Ok(None)
        }
        fn probe_agent_cli_version(
            &self,
            tag: &str,
            requirement: &crate::engine::agent::definition::CliMajorRequirement,
        ) -> crate::engine::container::agent_version::CliVersionStatus {
            use crate::engine::container::agent_version::{classify_cli_version, CliVersionStatus};
            self.version_probes
                .lock()
                .unwrap()
                .push((tag.into(), requirement.binary.clone()));
            match self.cli_version_line.lock().unwrap().as_deref() {
                Some(line) => classify_cli_version(requirement, line),
                None => CliVersionStatus::Unknown {
                    reason: "test builder cannot probe images".into(),
                },
            }
        }
        fn build_image(
            &self,
            request: &BuildRequest,
            on_line: &mut dyn FnMut(&str),
        ) -> Result<(), EngineError> {
            self.recipes
                .lock()
                .unwrap()
                .push(std::fs::read_to_string(&request.dockerfile).unwrap());
            self.recipe_paths
                .lock()
                .unwrap()
                .push(request.dockerfile.clone());
            let mut ignore = request.dockerfile.as_os_str().to_owned();
            ignore.push(".dockerignore");
            self.recipe_ignores
                .lock()
                .unwrap()
                .push(std::fs::read_to_string(ignore).ok());
            self.builds.lock().unwrap().push(request.reference.clone());
            on_line("builder stdout");
            if self.hold.load(Ordering::SeqCst) {
                self.build_entered.notify_one();
                let (lock, wake) = &self.released;
                let (released, _) = wake
                    .wait_timeout_while(
                        lock.lock().unwrap(),
                        std::time::Duration::from_secs(10),
                        |released| !*released,
                    )
                    .unwrap();
                assert!(*released, "test must release a held build");
            }
            if self.failing.lock().unwrap().contains(&request.reference) {
                return Err(EngineError::ImageBuildExitNonzero {
                    tag: request.reference.clone(),
                    exit_code: 1,
                    output: "Step 2/3 : RUN false\nERROR: process \"false\" exited 1".into(),
                });
            }
            let from = std::fs::read_to_string(&request.dockerfile)
                .unwrap()
                .lines()
                .find_map(|line| line.strip_prefix("FROM ").map(str::to_string));
            if let Some(parent) = from.and_then(|tag| self.id(&tag)) {
                let label = request.labels.get(INPUTS_LABEL);
                self.parents.lock().unwrap().push((
                    request.reference.clone(),
                    label.cloned().unwrap_or_default(),
                    parent,
                ));
            }
            let id = self.new_id();
            self.images.lock().unwrap().insert(
                request.reference.clone(),
                ImageMetadata {
                    manifest_digest: None,
                    id,
                    tags: vec![request.reference.clone()],
                    labels: request.labels.clone(),
                    size_bytes: 1,
                },
            );
            Ok(())
        }
        fn ready_agent(
            &self,
            _: &str,
            _: ReadyAgentOptions,
            _: &mut dyn UserMessageSink,
        ) -> Result<(), EngineError> {
            panic!("no agents")
        }
        fn build(&self, _: ResolvedAgentOptions) -> Result<Box<dyn AgentInstance>, EngineError> {
            panic!("no agents")
        }
        fn list_running(&self, _: &Session) -> Result<Vec<AgentHandle>, EngineError> {
            Ok(Vec::new())
        }
        fn list_running_all(&self) -> Result<Vec<AgentHandle>, EngineError> {
            Ok(Vec::new())
        }
        fn list_running_with_name_prefix(&self, _: &str) -> Result<Vec<AgentHandle>, EngineError> {
            Ok(Vec::new())
        }
        fn stats(&self, _: &AgentHandle) -> Result<AgentStats, EngineError> {
            panic!("no agents")
        }
        fn stop(&self, _: &AgentHandle) -> Result<(), EngineError> {
            panic!("no agents")
        }
        fn attach(&self, _: &AgentHandle) -> Result<Box<dyn AgentInstance>, EngineError> {
            panic!("no agents")
        }
    }
}

/// Input-change decisions of [`prepare_session_images`] with
/// [`MissingImages::Build`] (WI 0105): what is rebuilt, reused, kept or
/// fatal. A private directory and the in-process builder; no daemon.
#[cfg(test)]
mod prepare_tests {
    use super::test_runtime::BuildRuntime;
    use super::*;
    use crate::engine::image_prep::contracts::Sink;
    use awman_test_support::{TestCase, TestSandbox};

    struct Case {
        _sandbox: TestSandbox,
        root: PathBuf,
        runtime: Arc<BuildRuntime>,
        inputs: SessionImageInputs,
    }

    fn case(id: &'static str) -> Case {
        let sandbox = TestSandbox::for_test(TestCase::component(id));
        let root = sandbox.work().join("context");
        std::fs::create_dir_all(root.join(".awman")).unwrap();
        std::fs::write(root.join("Dockerfile.dev"), "FROM scratch\n").unwrap();
        std::fs::write(root.join(".awman/Dockerfile.a"), "FROM awman-x\nRUN a\n").unwrap();
        std::fs::write(root.join(".awman/Dockerfile.b"), "FROM awman-x\nRUN b\n").unwrap();
        let env = EnvSnapshot::from_full_env(
            [(
                "AWMAN_HOME".to_string(),
                sandbox.root().join("home").display().to_string(),
            )]
            .into(),
        );
        let inputs = SessionImageInputs {
            git_root: root.clone(),
            project_dockerfile: root.join("Dockerfile.dev"),
            env,
            data_home: sandbox.root().join("data"),
            setup_root: None,
            confine_recipes: false,
            pin_identity: false,
        };
        Case {
            _sandbox: sandbox,
            root,
            runtime: Arc::new(BuildRuntime::default()),
            inputs,
        }
    }

    impl Case {
        async fn prepare(&self) -> Result<StaleImageRefresh, EngineError> {
            self.runtime.builds.lock().unwrap().clear();
            prepare_session_images(
                self.runtime.clone(),
                &self.inputs,
                &["a".into(), "b".into()],
                MissingImages::Build,
                &mut Sink(vec![]),
            )
            .await
        }
        fn tags(&self) -> (String, String, String) {
            (
                project_image_tag(&self.root),
                agent_image_tag(&self.root, "a"),
                agent_image_tag(&self.root, "b"),
            )
        }
    }

    #[tokio::test]
    async fn missing_then_unchanged_then_each_input_change() {
        let c = case("engine::agent::image_freshness::prepare_tests::decisions");
        let (project, a, b) = c.tags();
        c.prepare().await.unwrap();
        assert_eq!(c.runtime.built(), [project.clone(), a.clone(), b.clone()]);
        // Unchanged inputs reuse everything.
        assert!(c.prepare().await.unwrap().rebuilt.is_empty());
        assert!(c.runtime.built().is_empty());
        // One agent recipe: only that agent.
        std::fs::write(c.root.join(".awman/Dockerfile.b"), "FROM awman-x\nRUN b2\n").unwrap();
        c.prepare().await.unwrap();
        assert_eq!(c.runtime.built(), std::slice::from_ref(&b));
        // The base: the base and every dependent agent.
        std::fs::write(c.root.join("Dockerfile.dev"), "FROM scratch\nRUN x\n").unwrap();
        c.prepare().await.unwrap();
        assert_eq!(c.runtime.built(), [project.clone(), a.clone(), b.clone()]);
        // An unlabeled image (an older awman's) is rebuilt.
        c.runtime.install(&a, None);
        c.prepare().await.unwrap();
        assert_eq!(c.runtime.built(), std::slice::from_ref(&a));
    }

    #[tokio::test]
    async fn failed_refresh_keeps_the_old_id_and_missing_failure_is_fatal() {
        let c = case("engine::agent::image_freshness::prepare_tests::failures");
        let (project, a, _) = c.tags();
        c.prepare().await.unwrap();
        let old = c.runtime.id(&project).unwrap();
        c.runtime.fail(&project, true);
        std::fs::write(c.root.join("Dockerfile.dev"), "FROM scratch\nRUN false\n").unwrap();
        let refresh = c.prepare().await.unwrap();
        assert_eq!(refresh.warnings.len(), 1);
        assert_eq!(refresh.warnings[0].image, project);
        assert_eq!(c.runtime.id(&project).unwrap(), old);
        // Agents stay keyed on the kept base, so they are reused.
        assert!(!refresh.rebuilt.contains(&a));

        c.runtime.images.lock().unwrap().remove(&project);
        let error = c.prepare().await.unwrap_err();
        assert!(
            matches!(&error, EngineError::ImageBuildFailed { tag, agent: None, .. } if *tag == project),
            "{error:?}"
        );
        let error = error.to_string();
        assert!(error.contains("failed to build project image"), "{error}");
    }

    #[tokio::test]
    async fn an_agent_only_copy_input_edit_rebuilds_that_agent() {
        let c = case("engine::agent::image_freshness::prepare_tests::agent_copy_input");
        let (_, a, _) = c.tags();
        std::fs::write(
            c.root.join(".awman/Dockerfile.a"),
            "FROM awman-x\nCOPY tool /tool\n",
        )
        .unwrap();
        std::fs::write(c.root.join("tool"), "v1").unwrap();
        c.prepare().await.unwrap();
        assert!(c.prepare().await.unwrap().rebuilt.is_empty());
        // Only the agent's own input changes; the base is untouched.
        std::fs::write(c.root.join("tool"), "v2").unwrap();
        let refresh = c.prepare().await.unwrap();
        assert_eq!(c.runtime.built(), std::slice::from_ref(&a));
        assert!(refresh.warnings.is_empty());
        // So does its recipe-specific ignore policy.
        std::fs::write(c.root.join(".awman/Dockerfile.a.dockerignore"), "tool\n").unwrap();
        c.prepare().await.unwrap();
        assert_eq!(c.runtime.built(), std::slice::from_ref(&a));
    }

    #[tokio::test]
    async fn the_pinned_agent_recipe_keeps_its_recipe_specific_ignore_policy() {
        let c = case("engine::agent::image_freshness::prepare_tests::pinned_ignore");
        std::fs::write(
            c.root.join(".awman/Dockerfile.a"),
            "FROM awman-x\nCOPY payload /payload\n",
        )
        .unwrap();
        std::fs::create_dir_all(c.root.join("payload")).unwrap();
        std::fs::write(c.root.join("payload/private.txt"), "secret").unwrap();
        std::fs::write(
            c.root.join(".awman/Dockerfile.a.dockerignore"),
            "payload/private.txt\n",
        )
        .unwrap();
        c.runtime.recipe_ignores.lock().unwrap().clear();
        c.prepare().await.unwrap();
        let (_, a, _) = c.tags();
        let builds = c.runtime.built();
        let ignores = c.runtime.recipe_ignores.lock().unwrap().clone();
        let index = builds.iter().position(|tag| tag == &a).unwrap();
        assert_eq!(ignores[index].as_deref(), Some("payload/private.txt\n"));
        // The copy is removed with the pinned recipe.
        let recipes = c.inputs.data_home.join("image-recipes");
        let left: Vec<_> = std::fs::read_dir(&recipes)
            .unwrap()
            .filter_map(Result::ok)
            .collect();
        assert!(left.is_empty(), "{left:?}");
    }

    async fn prepare_with(
        c: &Case,
        inputs: &SessionImageInputs,
        missing: MissingImages,
    ) -> Result<StaleImageRefresh, EngineError> {
        prepare_session_images(
            c.runtime.clone(),
            inputs,
            &["a".into(), "b".into()],
            missing,
            &mut Sink(vec![]),
        )
        .await
    }

    #[tokio::test]
    async fn an_unreadable_installed_image_fails_a_pinned_run_and_is_kept_for_a_repository() {
        let c = case("engine::agent::image_freshness::prepare_tests::unreadable");
        c.prepare().await.unwrap();
        c.runtime.builds.lock().unwrap().clear();
        *c.runtime.inspection_error.lock().unwrap() = Some("metadata endpoint down".into());
        // A run that pins image identity (a squad task) fails closed in
        // every mode.
        let pinned = c.inputs.clone().pinned();
        for missing in [
            MissingImages::Skip,
            MissingImages::Build,
            MissingImages::BuildMissingOnly,
        ] {
            let error = prepare_with(&c, &pinned, missing).await.unwrap_err();
            assert!(
                matches!(error, EngineError::ImageUnverifiable { .. }),
                "{missing:?}: {error:?}"
            );
            assert!(
                error.to_string().contains("could not verify image"),
                "{error}"
            );
        }
        // A repository keeps the installed image with a warning (WI 0163).
        for missing in [
            MissingImages::Skip,
            MissingImages::Build,
            MissingImages::BuildMissingOnly,
        ] {
            assert!(
                prepare_with(&c, &c.inputs, missing).await.is_ok(),
                "{missing:?}"
            );
        }
        assert!(c.runtime.built().is_empty());
        // Once the runtime answers again, the same inputs are reused.
        *c.runtime.inspection_error.lock().unwrap() = None;
        assert!(prepare_with(&c, &pinned, MissingImages::Build)
            .await
            .unwrap()
            .rebuilt
            .is_empty());
    }

    #[tokio::test]
    async fn a_project_owned_workflow_step_refuses_an_uninspectable_image() {
        let c = case("engine::agent::image_freshness::prepare_tests::owned_unreadable");
        let projects = crate::data::fs::path_guard::canonicalize_lenient(
            &c.root.parent().unwrap().join("projects"),
        );
        let root = projects.join("payments");
        std::fs::create_dir_all(root.join(".awman")).unwrap();
        std::fs::write(root.join("Dockerfile.dev"), "FROM scratch\n").unwrap();
        std::fs::write(root.join(".awman/Dockerfile.a"), "FROM awman-x\nRUN a\n").unwrap();
        std::fs::write(root.join(".awman/Dockerfile.b"), "FROM awman-x\nRUN b\n").unwrap();
        let mut inputs = c.inputs.clone();
        inputs.git_root = root.clone();
        inputs.project_dockerfile = root.join("Dockerfile.dev");
        inputs.setup_root = Some(crate::data::project::SetupRoot::Project {
            root,
            project_id: crate::data::project::ProjectId::new(),
            dir_name: crate::data::project::ProjectDirName::parse("payments").unwrap(),
        });
        prepare_with(&c, &inputs, MissingImages::Build)
            .await
            .unwrap();
        c.runtime.builds.lock().unwrap().clear();
        *c.runtime.inspection_error.lock().unwrap() = Some("metadata endpoint down".into());
        // The workflow's pool refresh and each step's own readiness pass
        // both refuse to run what they cannot inspect.
        for missing in [MissingImages::Skip, MissingImages::BuildMissingOnly] {
            let error = prepare_with(&c, &inputs, missing).await.unwrap_err();
            assert!(
                matches!(error, EngineError::ImageUnverifiable { .. }),
                "{missing:?}: {error:?}"
            );
        }
        assert!(c.runtime.built().is_empty());
    }

    /// Round 6 finding 5: a repository whose base cannot be inspected warns
    /// about it once per pass, keeps installed agent images, and refuses
    /// (as unverifiable) to build a missing one it cannot hash.
    #[tokio::test]
    async fn an_uninspectable_base_warns_once_and_fails_a_missing_agent() {
        let c = case("engine::agent::image_freshness::prepare_tests::uninspectable_base");
        let (project, a, _) = c.tags();
        c.prepare().await.unwrap();
        c.runtime.builds.lock().unwrap().clear();
        c.runtime.unreadable.lock().unwrap().insert(project.clone());
        let mut sink = Sink(vec![]);
        prepare_session_images(
            c.runtime.clone(),
            &c.inputs,
            &["a".into(), "b".into()],
            MissingImages::Build,
            &mut sink,
        )
        .await
        .unwrap();
        let about_base = sink.0.iter().filter(|m| m.contains(&project)).count();
        assert_eq!(about_base, 1, "{:?}", sink.0);
        assert!(c.runtime.built().is_empty());

        c.runtime.images.lock().unwrap().remove(&a);
        let error = c.prepare().await.unwrap_err();
        assert!(
            matches!(&error, EngineError::ImageUnverifiable { tag, .. } if *tag == project),
            "{error:?}"
        );
        assert!(c.runtime.built().is_empty());
    }

    /// A project-owned setup root over a fresh project folder.
    fn project_owned(c: &Case) -> SessionImageInputs {
        let projects = crate::data::fs::path_guard::canonicalize_lenient(
            &c.root.parent().unwrap().join("projects"),
        );
        let root = projects.join("payments");
        std::fs::create_dir_all(root.join(".awman")).unwrap();
        let mut inputs = c.inputs.clone();
        inputs.git_root = root.clone();
        inputs.project_dockerfile = root.join("Dockerfile.dev");
        inputs.setup_root = Some(crate::data::project::SetupRoot::Project {
            root,
            project_id: crate::data::project::ProjectId::new(),
            dir_name: crate::data::project::ProjectDirName::parse("payments").unwrap(),
        });
        inputs
    }

    /// Round 6 findings 1-3: agent-writable recipes (a project-owned setup
    /// folder, a worker lease's checkout) are read through one confined
    /// reader. A link in any component of a recipe or its `.dockerignore`
    /// path, or a FIFO, is refused (never followed, never blocking), for the
    /// project recipe, agent recipes and the preview alike. A repository's
    /// own recipes are still read as ordinary files.
    #[cfg(unix)]
    #[tokio::test]
    async fn confined_recipes_never_follow_a_link_in_any_component() {
        use std::os::unix::fs::symlink;
        let c = case("engine::agent::image_freshness::prepare_tests::confined_links");
        let outside = c.root.parent().unwrap().join("outside");
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(
            outside.join("Dockerfile"),
            "FROM scratch\nRUN echo secret\n",
        )
        .unwrap();
        std::fs::write(outside.join("Dockerfile.a"), "FROM awman-x\nRUN secret\n").unwrap();
        std::fs::write(outside.join("ignore"), "secret\n").unwrap();
        let owned = project_owned(&c);
        let lease = SessionImageInputs::at(&c.root, &c.root.join("Dockerfile.dev"), &c.inputs.env)
            .unwrap()
            .confined();
        fn unusable<T>(result: Result<T, EngineError>) -> bool {
            match result {
                Err(EngineError::ImageRecipeUnusable { .. }) => true,
                Err(other) => panic!("{other:?}"),
                Ok(_) => false,
            }
        }
        for inputs in [owned, lease] {
            let root = inputs.git_root.clone();
            std::fs::write(root.join("Dockerfile.dev"), "FROM scratch\n").unwrap();
            std::fs::write(root.join(".awman/Dockerfile.a"), "FROM awman-x\nRUN a\n").unwrap();
            assert!(inputs.stage_project("t", false).unwrap().is_some());
            assert!(inputs.read_agent_recipe("a").unwrap().is_some());

            // `runtime.dockerfile` naming a path through a linked directory.
            symlink(&outside, root.join("link")).unwrap();
            let mut linked = inputs.clone();
            linked.project_dockerfile = root.join("link/Dockerfile");
            assert!(unusable(linked.stage_project("t", false)));
            assert!(unusable(linked.project_inputs()));

            // The recipe's own ignore file as a link.
            symlink(
                outside.join("ignore"),
                root.join("Dockerfile.dev.dockerignore"),
            )
            .unwrap();
            assert!(unusable(inputs.stage_project("t", false)));
            std::fs::remove_file(root.join("Dockerfile.dev.dockerignore")).unwrap();
            symlink(
                outside.join("ignore"),
                root.join(".awman/Dockerfile.a.dockerignore"),
            )
            .unwrap();
            // Read once with the recipe, so it is refused before hashing.
            assert!(unusable(inputs.read_agent_recipe("a")));
            std::fs::remove_file(root.join(".awman/Dockerfile.a.dockerignore")).unwrap();

            // An agent recipe that is a FIFO is refused without blocking.
            std::fs::remove_file(root.join(".awman/Dockerfile.a")).unwrap();
            nix::unistd::mkfifo(
                &root.join(".awman/Dockerfile.a"),
                nix::sys::stat::Mode::from_bits_truncate(0o600),
            )
            .unwrap();
            assert!(unusable(inputs.read_agent_recipe("a")));
            let def = crate::engine::agent::AgentRegistry::resolve(
                &inputs.env,
                &crate::data::session::AgentName::new("claude").unwrap(),
                Some(&root),
            )
            .unwrap();
            std::fs::remove_file(root.join(".awman/Dockerfile.a")).unwrap();
            nix::unistd::mkfifo(
                &root.join(".awman/Dockerfile.claude"),
                nix::sys::stat::Mode::from_bits_truncate(0o600),
            )
            .unwrap();
            assert!(unusable(
                crate::engine::agent::preview_agent_dockerfile(&def, &inputs.recipes(), "t")
                    .map(|_| ())
            ));
            std::fs::remove_file(root.join(".awman/Dockerfile.claude")).unwrap();

            // A linked `.awman` directory.
            std::fs::remove_dir_all(root.join(".awman")).unwrap();
            symlink(&outside, root.join(".awman")).unwrap();
            assert!(unusable(inputs.read_agent_recipe("a")));
        }

        // A repository never follows a link out of its root either.
        std::fs::remove_dir_all(c.root.join(".awman")).unwrap();
        symlink(&outside, c.root.join(".awman")).unwrap();
        assert!(unusable(c.inputs.read_agent_recipe("a")));
    }

    /// Round 7 finding 1: a repository is mounted read-write into its
    /// agents' containers, so a link in it is agent-writable. A link that
    /// resolves to a regular file inside the root is followed (in-repo
    /// linked recipes keep working); one that leaves the root (relative,
    /// absolute or through a linked directory), a FIFO and an oversize
    /// recipe are refused as `ImageRecipeUnusable`, never read or blocked
    /// on. A refusal does not echo the target's contents.
    #[cfg(unix)]
    #[tokio::test]
    async fn repository_recipes_follow_links_only_inside_the_root() {
        use std::os::unix::fs::symlink;
        let c = case("engine::agent::image_freshness::prepare_tests::repository_links");
        let secret = c.root.parent().unwrap().join("credentials");
        std::fs::write(&secret, "aws_secret_access_key = hunter2\n").unwrap();
        let unusable = |result: Result<Option<Recipe>, EngineError>| match result {
            Err(error @ EngineError::ImageRecipeUnusable { .. }) => {
                assert!(!error.to_string().contains("hunter2"), "{error}");
                true
            }
            Err(other) => panic!("{other:?}"),
            Ok(_) => false,
        };
        let recipe = c.root.join(".awman/Dockerfile.a");

        // In-repo links: to a file, through a linked directory, and with an
        // absolute target inside the root.
        std::fs::create_dir_all(c.root.join("docker/agents")).unwrap();
        std::fs::write(c.root.join("docker/agents/a"), "FROM awman-x\nRUN linked\n").unwrap();
        std::fs::remove_file(&recipe).unwrap();
        symlink("../docker/agents/a", &recipe).unwrap();
        let read = c.inputs.read_agent_recipe("a").unwrap().unwrap();
        assert_eq!(read.bytes, b"FROM awman-x\nRUN linked\n");
        std::fs::remove_file(&recipe).unwrap();
        symlink(c.root.join("docker/agents/a"), &recipe).unwrap();
        assert!(c.inputs.read_agent_recipe("a").unwrap().is_some());
        symlink(c.root.join("docker"), c.root.join("linked")).unwrap();
        let mut inputs = c.inputs.clone();
        inputs.project_dockerfile = c.root.join("linked/agents/a");
        assert!(inputs.stage_project("t", false).unwrap().is_some());
        // A whole build through the linked agent recipe still works.
        c.prepare().await.unwrap();

        // Links out of the root: relative, absolute, a linked directory, and
        // `..` above the root.
        for target in [
            PathBuf::from("../../credentials"),
            secret.clone(),
            PathBuf::from("../docker/../../credentials"),
        ] {
            std::fs::remove_file(&recipe).unwrap();
            symlink(&target, &recipe).unwrap();
            assert!(unusable(c.inputs.read_agent_recipe("a")), "{target:?}");
        }
        std::fs::remove_file(&recipe).unwrap();
        std::fs::write(&recipe, "FROM awman-x\n").unwrap();
        symlink(c.root.parent().unwrap(), c.root.join("up")).unwrap();
        inputs.project_dockerfile = c.root.join("up/credentials");
        assert!(unusable(
            inputs.recipes().read_recipe(&inputs.project_dockerfile)
        ));
        assert!(matches!(
            inputs.stage_project("t", false),
            Err(EngineError::ImageRecipeUnusable { .. })
        ));
        // A configured recipe outside the root is refused, not read.
        inputs.project_dockerfile = secret.clone();
        assert!(unusable(inputs.recipes().read_recipe(&secret)));
        // An ignore file linked out of the root is refused with its recipe.
        symlink(&secret, c.root.join(".dockerignore")).unwrap();
        assert!(unusable(c.inputs.read_agent_recipe("a")));
        std::fs::remove_file(c.root.join(".dockerignore")).unwrap();

        // A FIFO is refused without blocking, and so is an oversize recipe.
        std::fs::remove_file(&recipe).unwrap();
        nix::unistd::mkfifo(&recipe, nix::sys::stat::Mode::from_bits_truncate(0o600)).unwrap();
        assert!(unusable(c.inputs.read_agent_recipe("a")));
        std::fs::remove_file(&recipe).unwrap();
        std::fs::write(&recipe, vec![b'#'; MAX_RECIPE_BYTES as usize + 1]).unwrap();
        assert!(unusable(c.inputs.read_agent_recipe("a")));
        // A missing recipe is still just missing.
        std::fs::remove_file(&recipe).unwrap();
        assert!(c.inputs.read_agent_recipe("a").unwrap().is_none());
        symlink("missing", &recipe).unwrap();
        assert!(c.inputs.read_agent_recipe("a").unwrap().is_none());
    }

    /// A repository reached through a linked parent (macOS's `/tmp`, a
    /// linked workspace folder) hashes its `COPY`/`ADD` sources instead of
    /// leaving them unreadable, so changing one rebuilds; the hashed context
    /// is the context the build is sent. A confined root reached the same
    /// way follows no link, so its recipe is refused.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_repository_under_a_linked_parent_hashes_its_copy_sources() {
        let c = case("engine::agent::image_freshness::prepare_tests::linked_parent");
        let linked = c.root.parent().unwrap().join("linked-parent");
        std::os::unix::fs::symlink(c.root.parent().unwrap(), &linked).unwrap();
        let alias = linked.join("context");
        let canonical = std::fs::canonicalize(&c.root).unwrap();
        std::fs::write(
            c.root.join("Dockerfile.dev"),
            "FROM scratch\nCOPY tool /tool\n",
        )
        .unwrap();
        std::fs::write(c.root.join("tool"), "v1").unwrap();
        std::fs::write(
            c.root.join(".awman/Dockerfile.a"),
            "FROM awman-x\nCOPY tool /tool\n",
        )
        .unwrap();
        let mut inputs = c.inputs.clone();
        inputs.git_root = alias.clone();
        inputs.project_dockerfile = alias.join("Dockerfile.dev");

        let (recipe, read) = inputs
            .recipes()
            .read_project(&inputs.project_dockerfile)
            .unwrap()
            .unwrap();
        assert_eq!(recipe.context, canonical);
        assert_eq!(read.files, ["tool"]);
        assert!(read.unresolved.is_empty(), "{:?}", read.unresolved);
        let build = inputs.stage_project("t", false).unwrap().unwrap();
        assert_eq!(build.inputs, read.hash);
        assert_eq!(
            build.request.context, canonical,
            "built from the hashed root"
        );
        let agent = inputs.read_agent_recipe("a").unwrap().unwrap();
        let agent_hash = inputs.agent_inputs("a", &agent, "sha256:1");
        let agent_build = inputs
            .stage_agent("a", "t", &agent, "awman-x", agent_hash.clone(), false)
            .unwrap();
        assert_eq!(agent_build.request.context, canonical);
        drop((build, agent_build));

        std::fs::write(c.root.join("tool"), "v2").unwrap();
        assert_ne!(inputs.project_inputs().unwrap(), Some(read.hash));
        let agent = inputs.read_agent_recipe("a").unwrap().unwrap();
        assert_ne!(inputs.agent_inputs("a", &agent, "sha256:1"), agent_hash);

        // A confined root keeps following no link anywhere in its path.
        assert!(matches!(
            inputs.confined().read_agent_recipe("a"),
            Err(EngineError::ImageRecipeUnusable { .. })
        ));
    }

    /// Round 7 finding 2: both ignore policies are read once with the
    /// recipe; the hash covers those bytes and the staged build carries the
    /// effective one beside its copy, so editing a live `.dockerignore`
    /// after hashing cannot change what the build sends. The recipe's own
    /// policy takes precedence over the root's, and a recipe without COPY
    /// sources keeps its old hash.
    #[tokio::test]
    async fn the_staged_ignore_policy_is_the_hashed_one() {
        let c = case("engine::agent::image_freshness::prepare_tests::staged_ignore");
        let staged_ignore = |build: &StagedBuild| {
            let mut path = build.request.dockerfile.as_os_str().to_owned();
            path.push(".dockerignore");
            std::fs::read_to_string(PathBuf::from(path)).unwrap()
        };
        std::fs::write(
            c.root.join("Dockerfile.dev"),
            "FROM scratch\nCOPY tool /tool\n",
        )
        .unwrap();
        std::fs::write(c.root.join("tool"), "v1").unwrap();
        // No policy at all: an empty one is staged, so the builder never
        // reads a root policy created later.
        let build = c.inputs.stage_project("t", false).unwrap().unwrap();
        assert_eq!(staged_ignore(&build), "");
        std::fs::write(c.root.join(".dockerignore"), "tool\n").unwrap();
        assert_eq!(staged_ignore(&build), "");
        drop(build);

        // The root policy: hashed and staged from the same read.
        let build = c.inputs.stage_project("t", false).unwrap().unwrap();
        assert_eq!(staged_ignore(&build), "tool\n");
        assert_eq!(
            Some(build.inputs.clone()),
            c.inputs.project_inputs().unwrap()
        );
        std::fs::write(c.root.join(".dockerignore"), "other\n").unwrap();
        assert_eq!(staged_ignore(&build), "tool\n");
        assert_ne!(
            Some(build.inputs.clone()),
            c.inputs.project_inputs().unwrap()
        );
        drop(build);

        // The recipe-specific policy takes precedence over the root's.
        std::fs::write(c.root.join("Dockerfile.dev.dockerignore"), "own\n").unwrap();
        let build = c.inputs.stage_project("t", false).unwrap().unwrap();
        assert_eq!(staged_ignore(&build), "own\n");
        drop(build);

        // An agent recipe: the same policy bytes are hashed and staged.
        std::fs::write(
            c.root.join(".awman/Dockerfile.a"),
            "FROM awman-x\nCOPY tool /tool\n",
        )
        .unwrap();
        let recipe = c.inputs.read_agent_recipe("a").unwrap().unwrap();
        assert_eq!(recipe.ignores.root.as_deref(), Some(&b"other\n"[..]));
        let hash = c.inputs.agent_inputs("a", &recipe, "sha256:1");
        std::fs::write(c.root.join(".dockerignore"), "changed\n").unwrap();
        let build = c
            .inputs
            .stage_agent("a", "t", &recipe, "awman-x", hash.clone(), false)
            .unwrap();
        assert_eq!(build.inputs, hash);
        assert_eq!(staged_ignore(&build), "other\n");
        let reread = c.inputs.read_agent_recipe("a").unwrap().unwrap();
        assert_ne!(c.inputs.agent_inputs("a", &reread, "sha256:1"), hash);
        drop(build);

        // A recipe without COPY sources hashes as it always has.
        let plain = c.inputs.read_agent_recipe("b").unwrap().unwrap();
        assert_eq!(
            c.inputs.agent_inputs("b", &plain, "sha256:1"),
            crate::data::image_inputs::agent_inputs_hash(&plain.bytes, "sha256:1")
        );
    }
}
