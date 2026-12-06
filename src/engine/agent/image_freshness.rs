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

    /// Inputs for `session`'s image setup root.
    pub fn for_session(session: &crate::data::session::Session) -> Result<Self, EngineError> {
        Self::for_setup_root(
            &crate::engine::image_prep::image_setup_root(session),
            &session.effective_config(),
        )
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
    fn fails_closed(&self) -> bool {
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
    /// installed base is compared with when the root has no recipe. Reads
    /// the build context: call it on the blocking pool.
    pub(crate) fn default_project_inputs(&self) -> InputsHash {
        crate::data::image_inputs::project_inputs_at(
            None,
            &crate::data::image_inputs::DirBuildContext::new(&self.git_root),
            &self
                .project_dockerfile
                .strip_prefix(&self.git_root)
                .unwrap_or(&self.project_dockerfile)
                .to_string_lossy(),
        )
        .hash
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
        let Some(staged) = stage_project_recipe(
            &self.data_home,
            &self.git_root,
            &self.project_dockerfile,
            self.confines_recipes(),
        )?
        else {
            return Ok(None);
        };
        let request =
            self.staged_request(tag, &self.project_dockerfile, staged.file.path(), no_cache)?;
        Ok(Some(StagedBuild {
            request,
            inputs: staged.hash.clone(),
            unresolved: staged.unresolved.clone(),
            _recipe: StagedCopy::Project { _copy: staged },
        }))
    }

    /// `agent`'s recipe bytes, read once. A project-owned setup folder is
    /// agent-writable, so its recipe is read without following any link.
    /// `Ok(None)` when there is no recipe. File I/O: call it on the
    /// blocking pool.
    pub(crate) fn read_agent_recipe(&self, agent: &str) -> Result<Option<Vec<u8>>, EngineError> {
        match &self.setup_root {
            Some(_) => read_setup_recipe(&self.git_root, agent),
            None => read_optional(&self.agent_dockerfile(agent)),
        }
    }

    /// `agent`'s recipe path in these images' root.
    pub(crate) fn agent_dockerfile(&self, agent: &str) -> PathBuf {
        RepoDockerfilePaths::new(&self.git_root).agent_dockerfile(agent)
    }

    /// The inputs hash of `agent`'s image built from `bytes` on the project
    /// image `project_id`. Reads the recipe's build inputs: call it on the
    /// blocking pool.
    pub(crate) fn agent_inputs(&self, agent: &str, bytes: &[u8], project_id: &str) -> InputsHash {
        crate::data::image_inputs::agent_inputs_hash_in(&self.git_root, agent, bytes, project_id)
    }

    /// Stage `bytes` (the recipe [`Self::read_agent_recipe`] returned and
    /// [`Self::agent_inputs`] hashed as `inputs`) for a build of `tag`, with
    /// its `FROM` pinned to `base` (BuildKit cannot use a local image ID
    /// there). File I/O: call it on the blocking pool.
    pub(crate) fn stage_agent(
        &self,
        agent: &str,
        tag: &str,
        bytes: &[u8],
        base: &str,
        inputs: InputsHash,
        no_cache: bool,
    ) -> Result<StagedBuild, EngineError> {
        let dockerfile = self.agent_dockerfile(agent);
        let pinned = PinnedRecipe::stage(
            &self.data_home.join("image-recipes"),
            &self.git_root,
            &dockerfile,
            bytes,
            base,
        )?;
        let request = self.staged_request(tag, &dockerfile, pinned.path(), no_cache)?;
        Ok(StagedBuild {
            request,
            inputs,
            unresolved: Vec::new(),
            _recipe: StagedCopy::Agent { _copy: pinned },
        })
    }

    /// A runtime build of `tag` from `dockerfile`'s staged copy `staged`.
    fn staged_request(
        &self,
        tag: &str,
        dockerfile: &Path,
        staged: &Path,
        no_cache: bool,
    ) -> Result<BuildRequest, EngineError> {
        let mut request = match &self.setup_root {
            Some(root) => BuildRequest::for_setup_root(tag, dockerfile, root, no_cache)?,
            None => BuildRequest::runtime(tag, dockerfile, &self.git_root, no_cache),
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
    /// The build specification for this staged build.
    pub(crate) fn spec(
        &self,
        store: &BuildStoreKey,
        repo: &crate::data::image_inputs::RepoKey,
        force: bool,
    ) -> ImageBuildSpec {
        ImageBuildSpec {
            request: self.request.clone(),
            store: store.clone(),
            inputs: self.inputs.clone(),
            repo: repo.clone(),
            force,
        }
    }
}

/// The private recipe copy a [`StagedBuild`] keeps alive.
enum StagedCopy {
    Project { _copy: StagedProjectRecipe },
    Agent { _copy: PinnedRecipe },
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
        let Some(bytes) = recipe else {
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
        let project_id = match inspect(&preparer, &runtime, &project_tag).await? {
            Ok(Some(image)) => image.id,
            Ok(None) => break,
            Err(error) if fails_closed => return Err(unverifiable(&project_tag, error)),
            Err(error) => {
                skip_unreadable(&project_tag, &error, sink);
                break;
            }
        };
        let tag = inputs.agent_tag(agent);
        let (bytes, expected) = {
            let (inputs, agent) = (inputs.clone(), agent.clone());
            preparer
                .blocking(move || {
                    let expected = inputs.agent_inputs(&agent, &bytes, &project_id);
                    (bytes, expected)
                })
                .await?
        };
        let Some(installed) = image_decision(
            &preparer,
            &runtime,
            &tag,
            &expected,
            (missing, fails_closed),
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
                .blocking(move || inputs.stage_agent(&agent, &tag, &bytes, &base, expected, false))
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

/// A project base recipe read once and copied privately (M8/M9).
struct StagedProjectRecipe {
    file: tempfile::NamedTempFile,
    _ignore: Option<PinnedIgnore>,
    hash: InputsHash,
    unresolved: Vec<crate::data::image_inputs::UnresolvedSource>,
}

/// Largest project recipe awman reads.
const MAX_PROJECT_RECIPE_BYTES: u64 = 1 << 20;

/// Read a regular, unlinked, bounded file without blocking on a FIFO or
/// device. `Ok(None)` when it does not exist.
pub(crate) fn read_setup_file_bounded(
    path: &std::path::Path,
    limit: u64,
) -> Result<Option<Vec<u8>>, EngineError> {
    use std::io::Read;
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    let file = match options.open(path) {
        Ok(file) => file,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(EngineError::io(path, e)),
    };
    let meta = file.metadata().map_err(|e| EngineError::io(path, e))?;
    if !meta.is_file() {
        return Err(EngineError::Config(format!(
            "{} must be a regular file",
            path.display()
        )));
    }
    let mut bytes = Vec::new();
    file.take(limit + 1)
        .read_to_end(&mut bytes)
        .map_err(|e| EngineError::io(path, e))?;
    if bytes.len() as u64 > limit {
        return Err(EngineError::Config(format!(
            "{} is larger than {limit} bytes",
            path.display()
        )));
    }
    Ok(Some(bytes))
}

/// Read the project recipe at `dockerfile` once, hash those bytes and copy
/// them privately (with any recipe-specific ignore policy beside the copy).
/// A confined (`owned`) recipe is agent-writable setup (a project-owned
/// folder, a worker lease's checkout): it is read bounded, as a regular
/// file, without following a link. A repository recipe keeps the ordinary
/// read the project hash has always used.
fn stage_project_recipe(
    data_home: &std::path::Path,
    root: &std::path::Path,
    dockerfile: &std::path::Path,
    owned: bool,
) -> Result<Option<StagedProjectRecipe>, EngineError> {
    let read = |path: &std::path::Path| {
        if owned {
            read_setup_file_bounded(path, MAX_PROJECT_RECIPE_BYTES)
        } else {
            read_optional(path)
        }
    };
    let Some(bytes) = read(dockerfile)? else {
        return Ok(None);
    };
    let rel = dockerfile
        .strip_prefix(root)
        .unwrap_or(dockerfile)
        .to_string_lossy()
        .into_owned();
    let crate::data::image_inputs::ProjectInputs {
        hash, unresolved, ..
    } = crate::data::image_inputs::project_inputs_at(
        Some(&bytes),
        &crate::data::image_inputs::DirBuildContext::new(root),
        &rel,
    );
    let recipes = data_home.join("image-recipes");
    crate::data::fs::private_files::create_private_dir(&recipes)?;
    let file =
        tempfile::NamedTempFile::new_in(&recipes).map_err(|e| EngineError::io(&recipes, e))?;
    std::fs::write(file.path(), &bytes).map_err(|e| EngineError::io(file.path(), e))?;
    // Keep a recipe-specific ignore policy beside the private copy.
    let mut ignore_name = dockerfile.as_os_str().to_owned();
    ignore_name.push(".dockerignore");
    let ignore = match read(std::path::Path::new(&ignore_name))? {
        Some(policy) => {
            let mut target = file.path().as_os_str().to_owned();
            target.push(".dockerignore");
            let target = std::path::PathBuf::from(target);
            std::fs::write(&target, policy).map_err(|e| EngineError::io(&target, e))?;
            Some(PinnedIgnore(target))
        }
        None => None,
    };
    Ok(Some(StagedProjectRecipe {
        file,
        _ignore: ignore,
        hash,
        unresolved,
    }))
}

/// Removes the pinned recipe's ignore file when the build is done.
struct PinnedIgnore(std::path::PathBuf);

impl Drop for PinnedIgnore {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

/// A build copy of an agent recipe with its `FROM` bound to the project base
/// tag (BuildKit cannot resolve a local image ID there), staged privately
/// under `recipes`. Docker reads a recipe-specific ignore policy only beside
/// the recipe it builds (`<recipe>.dockerignore`), and it takes precedence
/// over the context root's, so the recipe's own policy is copied beside the
/// pinned copy. Both files are removed on drop.
pub(crate) struct PinnedRecipe {
    file: tempfile::NamedTempFile,
    _ignore: Option<PinnedIgnore>,
}

impl PinnedRecipe {
    /// Pin `bytes`, the recipe at `dockerfile` inside build context `root`,
    /// to `base`.
    pub(crate) fn stage(
        recipes: &std::path::Path,
        root: &std::path::Path,
        dockerfile: &std::path::Path,
        bytes: &[u8],
        base: &str,
    ) -> Result<Self, EngineError> {
        let text = crate::data::image_inputs::bind_project_base(bytes, base, base)
            .map_err(EngineError::Config)?;
        crate::data::fs::private_files::create_private_dir(recipes)?;
        let file =
            tempfile::NamedTempFile::new_in(recipes).map_err(|e| EngineError::io(recipes, e))?;
        std::fs::write(file.path(), text).map_err(|e| EngineError::io(file.path(), e))?;
        let ignore = pin_recipe_ignore(root, dockerfile, file.path())?;
        Ok(Self {
            file,
            _ignore: ignore,
        })
    }

    /// The pinned copy to build.
    pub(crate) fn path(&self) -> &std::path::Path {
        self.file.path()
    }
}

/// Copy the recipe's `.dockerignore` (read without following a
/// link) beside the pinned recipe as `<pinned>.dockerignore`, so the build
/// applies the same policy as a build of the recipe itself.
fn pin_recipe_ignore(
    root: &std::path::Path,
    dockerfile: &std::path::Path,
    pinned: &std::path::Path,
) -> Result<Option<PinnedIgnore>, EngineError> {
    use crate::data::image_inputs::{BuildContext, ContextEntry, DirBuildContext};
    let context = DirBuildContext::new(root);
    let relative = dockerfile
        .strip_prefix(root)
        .ok()
        .and_then(std::path::Path::to_str)
        .ok_or_else(|| EngineError::Config("build recipe must be inside its context".into()))?;
    let rel = format!("{relative}.dockerignore");
    match context.kind(&rel) {
        ContextEntry::File => {}
        ContextEntry::Missing => return Ok(None),
        _ => {
            return Err(EngineError::Config(format!(
                "{} must be a regular file",
                root.join(&rel).display()
            )))
        }
    }
    let bytes = context
        .read(&rel)
        .map_err(|e| EngineError::io(root.join(&rel), e))?;
    let mut target = pinned.as_os_str().to_owned();
    target.push(".dockerignore");
    let target = std::path::PathBuf::from(target);
    std::fs::write(&target, bytes).map_err(|e| EngineError::io(&target, e))?;
    Ok(Some(PinnedIgnore(target)))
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
            skip_unreadable(tag, &source, sink);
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
/// and the session carries on with it, as it did before labels existed
/// (WI 0163). A project-owned or pinned run never gets here.
fn skip_unreadable<S: ImagePreparationSink + ?Sized>(tag: &str, error: &EngineError, sink: &mut S) {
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
        expected_inputs: expected.as_str().to_string(),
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
    let tag = spec.request.reference.clone();
    let expected = spec.inputs.clone();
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

/// A project-owned setup's agent recipe, read without following any link.
fn read_setup_recipe(root: &Path, agent: &str) -> Result<Option<Vec<u8>>, EngineError> {
    use crate::data::image_inputs::{BuildContext, ContextEntry, DirBuildContext};
    let context = DirBuildContext::new(root);
    let rel = format!(".awman/Dockerfile.{agent}");
    match context.kind(&rel) {
        ContextEntry::File => context
            .read(&rel)
            .map(Some)
            .map_err(|e| EngineError::io(root.join(&rel), e)),
        ContextEntry::Missing => Ok(None),
        _ => Err(EngineError::Config(format!(
            "{} must be a regular file",
            root.join(&rel).display()
        ))),
    }
}

fn read_optional(path: &Path) -> Result<Option<Vec<u8>>, EngineError> {
    match std::fs::read(path) {
        Ok(bytes) => Ok(Some(bytes)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(EngineError::io(path, error)),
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
        /// The recipe-specific ignore policy beside each built recipe, as
        /// Docker would read it (`<recipe>.dockerignore`).
        pub recipe_ignores: Mutex<Vec<Option<String>>>,
        pub inspection_error: Mutex<Option<String>>,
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
}
