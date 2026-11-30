//! One build input for runtime and source-bound image builds.
use crate::data::oci_identity::OciPlatform;
use std::path::{Path, PathBuf};
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BuildTarget {
    Runtime,
    Docker { endpoint: String },
    Apple,
}

impl BuildTarget {
    /// The builder as named in messages: the container system and, for
    /// Docker, the endpoint it is bound to.
    pub fn describe(&self) -> String {
        match self {
            Self::Docker { endpoint } => format!("Docker at {endpoint}"),
            Self::Runtime => "selected runtime".to_string(),
            Self::Apple => "Apple Containers".to_string(),
        }
    }
}

#[derive(Debug, Clone)]
pub struct BuildRequest {
    /// Explicit labels supplied by image prep. Legacy runtime callers leave
    /// this empty and image prep derives them before invoking the backend.
    pub labels: std::collections::BTreeMap<String, String>,
    /// `Runtime` preserves the selected CLI's ordinary build defaults;
    /// explicit Docker/Apple sources belong to `HostLocalImageBuilder`.
    pub target: BuildTarget,
    pub reference: String,
    pub dockerfile: PathBuf,
    pub context: PathBuf,
    /// Required platform for source-bound builds. Ordinary runtime builds
    /// retain the CLI's defaults instead of adding a platform flag.
    pub platform: OciPlatform,
    /// `--build-arg` values; empty for every current ready build, as for the
    /// Docker runtime's builds.
    pub build_args: Vec<(String, String)>,
    pub no_cache: bool,
    /// Cancels the build: the host CLI runner kills and reaps the builder
    /// process when it fires, so a cancelled run never leaves one running
    /// (or publishing an image) behind. Default: never cancelled.
    pub cancel: crate::engine::oci::CancelToken,
    /// The typed setup root this build belongs to, when the caller knows it.
    /// For a project-owned root it decides the image family and repo label
    /// (`awman-project-<dir>-<id8>`, `project-<uuid>`) instead of the build
    /// context folder name, and the context must be exactly that project
    /// folder. `None` keeps the legacy context-derived identity.
    pub setup_root: Option<crate::data::project::SetupRoot>,
    /// The exact private copy awman staged from a recipe inside the setup
    /// root, to bind the parent image tag. A project-owned build accepts
    /// that one file as its Dockerfile; the build context is unchanged. Set
    /// only by [`Self::use_staged_recipe`].
    pub(crate) staged_recipe: Option<PathBuf>,
}

impl BuildRequest {
    /// Ordinary runtime builds retain the runtime CLI's platform defaults.
    pub fn runtime(reference: &str, dockerfile: &Path, context: &Path, no_cache: bool) -> Self {
        Self {
            labels: Default::default(),
            target: BuildTarget::Runtime,
            reference: reference.into(),
            dockerfile: dockerfile.into(),
            context: context.into(),
            platform: OciPlatform::host_linux(),
            build_args: Vec::new(),
            no_cache,
            cancel: Default::default(),
            setup_root: None,
            staged_recipe: None,
        }
    }

    pub fn with_inputs(
        mut self,
        inputs: &crate::data::image_inputs::InputsHash,
        repo: &crate::data::image_inputs::RepoKey,
    ) -> Self {
        self.labels.insert(
            crate::data::image_inputs::INPUTS_LABEL.into(),
            inputs.as_str().into(),
        );
        self.labels.insert(
            crate::data::image_inputs::REPO_LABEL.into(),
            repo.as_str().into(),
        );
        self
    }

    /// The Docker and Apple runtimes build only ordinary runtime requests:
    /// their CLI defaults decide the endpoint and platform. A source-bound
    /// target or build arguments would be silently lost there, so they are
    /// refused instead; source-bound builds go through
    /// `HostLocalImageBuilder`.
    pub fn require_runtime_build(&self) -> Result<(), crate::engine::error::EngineError> {
        self.validate_setup_context()?;
        if self.target != BuildTarget::Runtime {
            return Err(crate::engine::error::EngineError::Config(format!(
                "a runtime image build cannot target {}; source-bound builds go through the \
                 builtin runtime's image builder",
                self.target.describe()
            )));
        }
        if !self.build_args.is_empty() {
            return Err(crate::engine::error::EngineError::Config(
                "a runtime image build does not take build arguments".into(),
            ));
        }
        Ok(())
    }
}

impl BuildRequest {
    /// An ordinary runtime build of `dockerfile` for `root`'s image family.
    ///
    /// The build context is always `root.path()`. For a project-owned root
    /// it is exactly the `<projects dir>/<dir_name>` folder (never the awman
    /// home, the projects directory or a common repository parent), the
    /// Dockerfile must lie inside it, and bound repository code is never
    /// part of the context: repositories reach containers only through
    /// runtime mounts. A repository root keeps today's behaviour.
    pub fn for_setup_root(
        reference: &str,
        dockerfile: &Path,
        root: &crate::data::project::SetupRoot,
        no_cache: bool,
    ) -> Result<Self, crate::engine::error::EngineError> {
        let mut request = Self::runtime(reference, dockerfile, root.path(), no_cache);
        if root.is_project_owned() {
            request.setup_root = Some(root.clone());
            request.validate_setup_context()?;
        }
        Ok(request)
    }

    /// The recipe's bytes, for staging a bound copy. A project folder is
    /// agent-writable, so its recipe must lie inside it and is read without
    /// following any link.
    pub(crate) fn read_recipe(&self) -> Result<Vec<u8>, crate::engine::error::EngineError> {
        use crate::data::image_inputs::{BuildContext, ContextEntry, DirBuildContext};
        use crate::data::project::SetupRoot;
        use crate::engine::error::EngineError;
        let unreadable = |e: std::io::Error| EngineError::io(&self.dockerfile, e);
        let Some(SetupRoot::Project { root, .. }) = &self.setup_root else {
            return std::fs::read(&self.dockerfile).map_err(unreadable);
        };
        self.validate_setup_context()?;
        if self.staged_recipe.as_deref() == Some(self.dockerfile.as_path()) {
            return std::fs::read(&self.dockerfile).map_err(unreadable);
        }
        let refused = || {
            EngineError::Config(format!(
                "project Dockerfile {} must be a regular file inside the project folder",
                self.dockerfile.display()
            ))
        };
        let relative = self
            .dockerfile
            .strip_prefix(root)
            .ok()
            .and_then(|path| path.to_str())
            .ok_or_else(refused)?;
        let context = DirBuildContext::new(root);
        if !matches!(context.kind(relative), ContextEntry::File) {
            return Err(refused());
        }
        context.read(relative).map_err(unreadable)
    }

    /// Build from `staged`, a private copy of this request's recipe.
    pub(crate) fn use_staged_recipe(&mut self, staged: &Path) {
        self.dockerfile = staged.into();
        self.staged_recipe = Some(staged.into());
    }

    /// The base (project) image tag this build's family derives from.
    pub fn base_image_tag(&self) -> String {
        match &self.setup_root {
            Some(root) => crate::data::image_tags::setup_project_image_tag(root),
            None => crate::data::image_tags::project_image_tag(&self.context),
        }
    }

    /// Check a project-owned build's context: the exact, real project
    /// folder admitted by [`MountAuthority::project_setup`], with the
    /// Dockerfile inside it. A no-op for repository builds.
    ///
    /// [`MountAuthority::project_setup`]: crate::data::mount_authority::MountAuthority::project_setup
    pub fn validate_setup_context(&self) -> Result<(), crate::engine::error::EngineError> {
        use crate::data::project::SetupRoot;
        use crate::engine::error::EngineError;
        let Some(SetupRoot::Project { root, dir_name, .. }) = &self.setup_root else {
            return Ok(());
        };
        if self.context != *root {
            return Err(EngineError::Config(format!(
                "project image build context {} must be the project folder {}",
                self.context.display(),
                root.display()
            )));
        }
        let parent = root.parent().ok_or_else(|| {
            EngineError::Config(format!("{} has no projects directory", root.display()))
        })?;
        if root.file_name().and_then(|n| n.to_str()) != Some(dir_name.as_str()) {
            return Err(EngineError::Config(format!(
                "project folder {} does not match project directory {dir_name}",
                root.display()
            )));
        }
        let authority =
            crate::data::mount_authority::MountAuthority::project_setup(parent, dir_name.as_str())
                .map_err(|e| EngineError::Config(format!("project build context refused: {e}")))?;
        let dockerfile = crate::data::fs::path_guard::canonicalize_lenient(&self.dockerfile);
        let staged = self.staged_recipe.as_deref() == Some(self.dockerfile.as_path())
            && std::fs::symlink_metadata(&self.dockerfile).is_ok_and(|m| m.is_file());
        if !staged && !dockerfile.starts_with(authority.root()) {
            return Err(EngineError::Config(format!(
                "project Dockerfile {} is outside the project folder {}; project builds use only \
                 the project folder as their context",
                self.dockerfile.display(),
                root.display()
            )));
        }
        Ok(())
    }
}
