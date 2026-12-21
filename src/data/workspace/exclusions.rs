//! Typed workspace exclusion plans and overlay-conflict resolution — Layer 0.
//!
//! `workspace.excludedDirs` / `workspace.excludedFiles` are resolved here for
//! one launch, after the launch's repository selection:
//!
//! 1. [`WorkspaceExclusionDeclarations`] keeps every layer's validated
//!    entries with their sources: global, every bound repository's own
//!    `.awman/config.json` (or the Default checkout's), project, task,
//!    environment and `--set`. It is read from the raw configuration layers
//!    (never the flat merged union) and covers all bindings, so a workflow
//!    that later selects a subset of repositories loses no rule.
//! 2. [`resolve_workspace_exclusions`] evaluates the declarations against
//!    the selected [`WorkspaceExclusionMount`]s only. Global entries are
//!    observed under each mount root and silently dropped when verifiably
//!    absent; every other entry applies even to a missing path. Entries are
//!    deduplicated by (owning mount, relative path) at every addition,
//!    keeping the first position and every contributing source.
//!    Contradictory kinds are refused before covered descendants collapse.
//! 3. Directory overlays are compared with the surviving targets on both the
//!    host side (exposure) and the guest side (coverage). A direct
//!    `-o`/`--overlay` request wins for this launch only; any other overlay
//!    is dropped and the exclusion kept. Each distinct conflict yields one
//!    [`WorkspaceExclusionWarning`]. Nothing is ever persisted.
//!
//! Filesystem observation is delegated to a [`WorkspaceExclusionProbe`]
//! (metadata only, no link is followed); the merge itself is pure.

use std::fmt;
use std::path::{Path, PathBuf};

use crate::data::config::effective::{ConfigLayers, Layer};
use crate::data::config::overlays::{
    DirectorySpec, OverlayOrigin, OverlayPermission, OverlaySource, SourcedOverlay, TypedOverlay,
};
use crate::data::config::workspace::{
    WorkspaceConfig, WorkspaceExclusionError, EXCLUDED_DIRS_KEY, EXCLUDED_FILES_KEY,
};
pub use crate::data::config::workspace::{
    WorkspaceExclusionKind, WorkspaceExclusionSource, WorkspaceRelativePath,
};
use crate::data::config::{ConfigFile, EffectiveConfig};
use crate::data::error::DataError;
use crate::data::fs::overlay_paths::OverlayPathResolver;
use crate::data::message::{MessageLevel, UserMessage, UserMessageSink};
use crate::data::mount_authority::SourceIdentity;
use crate::data::project::RepoBindingId;

use super::exclusion_probe::{
    HostExclusionProbe, ProbeProblem, TargetObservation, WorkspaceExclusionProbe,
};
use super::{is_normalized_guest_path, WorkspaceAccess};

// ─── Errors ──────────────────────────────────────────────────────────────────

/// Why an exclusion plan cannot be built or no longer holds.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum WorkspaceExclusionPlanError {
    /// A declaration is invalid, contradicts another, or names an unsafe or
    /// mismatched path. Names the key, entry, scope, binding and file.
    #[error("{0}")]
    Declaration(WorkspaceExclusionError),
    /// A selected mount root is unusable for exclusions.
    #[error("workspace exclusions cannot use the mount at {host_root}: {reason}")]
    Mount { host_root: PathBuf, reason: String },
    /// An explicit overlay asks for a grant the plan cannot represent.
    #[error("overlay {overlay} cannot be granted inside excluded {kind} {target}: {reason}")]
    Overlay {
        overlay: String,
        kind: &'static str,
        target: PathBuf,
        reason: String,
    },
    /// A path changed between planning and the pre-create recheck.
    #[error(
        "workspace exclusion target {path} changed before the container was created: {reason}"
    )]
    Changed { path: PathBuf, reason: String },
}

impl From<WorkspaceExclusionError> for WorkspaceExclusionPlanError {
    fn from(e: WorkspaceExclusionError) -> Self {
        Self::Declaration(e)
    }
}

impl WorkspaceExclusionPlanError {
    /// Whether the user must fix configuration (as opposed to a host change).
    pub fn is_refusal(&self) -> bool {
        matches!(self, Self::Declaration(_) | Self::Overlay { .. })
    }
}

fn declaration_error(
    kind: WorkspaceExclusionKind,
    path: &WorkspaceRelativePath,
    source: &WorkspaceExclusionSource,
    reason: impl Into<String>,
) -> WorkspaceExclusionPlanError {
    WorkspaceExclusionPlanError::Declaration(WorkspaceExclusionError {
        key: kind.key(),
        path: path.to_string(),
        source: source.clone(),
        reason: reason.into(),
    })
}

fn sources_text(sources: &[WorkspaceExclusionSource]) -> String {
    sources
        .iter()
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join("; ")
}

// ─── Declarations ────────────────────────────────────────────────────────────

/// One layer's validated entries, in declared order, deduplicated.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkspaceExclusionLayer {
    source: WorkspaceExclusionSource,
    dirs: Vec<WorkspaceRelativePath>,
    files: Vec<WorkspaceRelativePath>,
}

impl WorkspaceExclusionLayer {
    fn from_config(
        config: &WorkspaceConfig,
        source: WorkspaceExclusionSource,
    ) -> Result<Option<Self>, WorkspaceExclusionError> {
        let (dirs, files) = config.validated(&source)?;
        Ok((!dirs.is_empty() || !files.is_empty()).then_some(Self {
            source,
            dirs,
            files,
        }))
    }

    fn from_file(
        file: &ConfigFile,
        source: WorkspaceExclusionSource,
    ) -> Result<Option<Self>, WorkspaceExclusionError> {
        match &file.workspace {
            Some(config) => Self::from_config(config, source),
            None => Ok(None),
        }
    }

    /// Environment or `--set` additions, in order. A reset (`null`) affects
    /// only its own layer, so it contributes nothing here.
    fn from_overrides(
        pairs: &[(String, serde_json::Value)],
        layer: Layer,
    ) -> Result<Option<Self>, WorkspaceExclusionError> {
        let mut config = WorkspaceConfig::default();
        for (path, value) in pairs {
            let list = match path.as_str() {
                EXCLUDED_DIRS_KEY => &mut config.excluded_dirs,
                EXCLUDED_FILES_KEY => &mut config.excluded_files,
                _ => continue,
            };
            if let Some(items) = value.as_array() {
                list.get_or_insert_with(Vec::new).extend(
                    items
                        .iter()
                        .filter_map(|item| item.as_str().map(str::to_owned)),
                );
            }
        }
        Self::from_config(&config, WorkspaceExclusionSource::new(layer))
    }

    pub fn source(&self) -> &WorkspaceExclusionSource {
        &self.source
    }

    /// Entries of `kind`, in declared order.
    pub fn entries(&self, kind: WorkspaceExclusionKind) -> &[WorkspaceRelativePath] {
        match kind {
            WorkspaceExclusionKind::Directory => &self.dirs,
            WorkspaceExclusionKind::File => &self.files,
        }
    }

    fn all(&self) -> impl Iterator<Item = (WorkspaceExclusionKind, &WorkspaceRelativePath)> {
        self.dirs
            .iter()
            .map(|p| (WorkspaceExclusionKind::Directory, p))
            .chain(self.files.iter().map(|p| (WorkspaceExclusionKind::File, p)))
    }
}

/// Every exclusion declaration of one invocation, for all bindings.
///
/// Built from the invoking session's raw configuration layers, before any
/// worktree substitution, subdirectory switch or repository selection, and
/// kept unchanged for every launch of that invocation.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct WorkspaceExclusionDeclarations {
    global: Option<WorkspaceExclusionLayer>,
    /// Keyed by owning binding; `None` is the Default checkout.
    repos: Vec<(Option<RepoBindingId>, WorkspaceExclusionLayer)>,
    /// Project, task, environment and `--set`, in that order.
    shared: Vec<WorkspaceExclusionLayer>,
}

impl WorkspaceExclusionDeclarations {
    /// From an effective configuration's raw layers. `default_root` is the
    /// Default checkout whose `.awman/config.json` the repo layer was read
    /// from (for diagnostics); it is ignored in a named project.
    pub fn from_config(
        config: &EffectiveConfig,
        default_root: Option<&Path>,
    ) -> Result<Self, WorkspaceExclusionPlanError> {
        let global_file = crate::data::config::file::global_config_path(config.env()).ok();
        Self::from_layers(config.layers(), global_file.as_deref(), default_root)
    }

    /// From raw layers. In a named project every bound repository's own file
    /// (`mounted_repos`, both setup modes) is used and the merged repo layer
    /// is ignored; otherwise the repo layer belongs to the Default checkout.
    pub fn from_layers(
        layers: &ConfigLayers,
        global_file: Option<&Path>,
        default_root: Option<&Path>,
    ) -> Result<Self, WorkspaceExclusionPlanError> {
        let mut global_source = WorkspaceExclusionSource::new(Layer::Global);
        if let Some(path) = global_file {
            global_source = global_source.with_file(path);
        }
        let global = WorkspaceExclusionLayer::from_file(&layers.global, global_source)?;
        let mut repos = Vec::new();
        let mut shared = Vec::new();
        if let Some(project) = &layers.project {
            for policy in &layers.mounted_repos {
                let source = WorkspaceExclusionSource::new(Layer::Repo)
                    .with_binding(policy.binding)
                    .with_file(crate::data::config::file::repo_config_path(&policy.root));
                if let Some(layer) = WorkspaceExclusionLayer::from_file(&policy.file, source)? {
                    repos.push((Some(policy.binding), layer));
                }
            }
            let source = WorkspaceExclusionSource::new(Layer::Project).with_file(&project.path);
            shared.extend(WorkspaceExclusionLayer::from_file(&project.file, source)?);
        } else {
            let mut source = WorkspaceExclusionSource::new(Layer::Repo);
            if let Some(root) = default_root {
                source = source.with_file(crate::data::config::file::repo_config_path(root));
            }
            if let Some(layer) = WorkspaceExclusionLayer::from_file(&layers.repo, source)? {
                repos.push((None, layer));
            }
        }
        if let Some(task) = &layers.task {
            shared.extend(WorkspaceExclusionLayer::from_file(
                task,
                WorkspaceExclusionSource::new(Layer::Task),
            )?);
        }
        shared.extend(WorkspaceExclusionLayer::from_overrides(
            &layers.env.0,
            Layer::Env,
        )?);
        shared.extend(WorkspaceExclusionLayer::from_overrides(
            &layers.set.0,
            Layer::Set,
        )?);
        Ok(Self {
            global,
            repos,
            shared,
        })
    }

    /// No layer declares any exclusion.
    pub fn is_empty(&self) -> bool {
        self.global.is_none() && self.repos.is_empty() && self.shared.is_empty()
    }

    pub fn global(&self) -> Option<&WorkspaceExclusionLayer> {
        self.global.as_ref()
    }

    /// The repository layer owned by `binding` (`None`: Default checkout).
    pub fn repo(&self, binding: Option<RepoBindingId>) -> Option<&WorkspaceExclusionLayer> {
        self.repos
            .iter()
            .find(|(owner, _)| *owner == binding)
            .map(|(_, layer)| layer)
    }

    /// Layers applied to every mount after its repository layer.
    pub fn shared(&self) -> &[WorkspaceExclusionLayer] {
        &self.shared
    }
}

impl crate::data::session::Session {
    /// The invoking session's exclusion declarations. Call before any
    /// worktree substitution and keep the result for the invocation.
    pub fn workspace_exclusion_declarations(
        &self,
    ) -> Result<WorkspaceExclusionDeclarations, WorkspaceExclusionPlanError> {
        WorkspaceExclusionDeclarations::from_config(
            &self.effective_config(),
            Some(self.definition_root()),
        )
    }
}

// ─── Mounts and plans ────────────────────────────────────────────────────────

/// One selected workspace mount a launch actually renders.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkspaceExclusionMount {
    binding: Option<RepoBindingId>,
    host_root: PathBuf,
    guest_root: PathBuf,
    access: WorkspaceAccess,
}

impl WorkspaceExclusionMount {
    /// The Default session's single workspace mount.
    pub fn default_mount(
        host_root: impl Into<PathBuf>,
        guest_root: impl Into<PathBuf>,
        access: WorkspaceAccess,
    ) -> Self {
        Self {
            binding: None,
            host_root: host_root.into(),
            guest_root: guest_root.into(),
            access,
        }
    }

    /// One mounted project repository.
    pub fn repository(
        binding: RepoBindingId,
        host_root: impl Into<PathBuf>,
        guest_root: impl Into<PathBuf>,
        access: WorkspaceAccess,
    ) -> Self {
        Self {
            binding: Some(binding),
            host_root: host_root.into(),
            guest_root: guest_root.into(),
            access,
        }
    }

    pub fn binding(&self) -> Option<RepoBindingId> {
        self.binding
    }
    pub fn host_root(&self) -> &Path {
        &self.host_root
    }
    pub fn guest_root(&self) -> &Path {
        &self.guest_root
    }
    pub fn access(&self) -> WorkspaceAccess {
        self.access
    }
    /// The mount for messages: host root and owning binding.
    fn describe(&self) -> String {
        match self.binding {
            Some(binding) => format!(
                "{} (repository binding {binding})",
                self.host_root.display()
            ),
            None => self.host_root.display().to_string(),
        }
    }
}

/// A resolved directory overlay mapping with every source that declared it.
/// The host side is absolute and normalized; the guest side is a Linux path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DirectoryMapping {
    host: PathBuf,
    guest: PathBuf,
    permission: OverlayPermission,
    sources: Vec<OverlayOrigin>,
}

impl DirectoryMapping {
    pub fn host(&self) -> &Path {
        &self.host
    }
    pub fn guest(&self) -> &Path {
        &self.guest
    }
    pub fn permission(&self) -> OverlayPermission {
        self.permission
    }
    pub fn sources(&self) -> &[OverlayOrigin] {
        &self.sources
    }
    /// Requested directly for this launch (`-o`/`--overlay` or its TUI/API
    /// equivalent). Only such a mapping may override an exclusion.
    pub fn is_explicit(&self) -> bool {
        self.sources.iter().any(|o| o.source == OverlaySource::Cli)
    }
    /// The `dir(host:guest[:ro])` spelling, for messages.
    pub fn expression(&self) -> String {
        let mode = match self.permission {
            OverlayPermission::ReadOnly => ":ro",
            OverlayPermission::ReadWrite => "",
        };
        format!(
            "dir({}:{}{mode})",
            self.host.display(),
            self.guest.display()
        )
    }
    /// The mapping as an unresolved overlay spec.
    pub fn to_directory_spec(&self) -> DirectorySpec {
        DirectorySpec {
            host: self.host.to_string_lossy().into_owned(),
            container: self.guest.to_string_lossy().into_owned(),
            permission: self.permission,
        }
    }
    fn sources_text(&self) -> String {
        let mut labels: Vec<String> = Vec::new();
        for origin in &self.sources {
            let mut label = origin.source.label().to_string();
            if let Some(binding) = origin.binding {
                label.push_str(&format!(", repository binding {binding}"));
            }
            if let Some(file) = &origin.file {
                label.push_str(&format!(", file {}", file.display()));
            }
            if !labels.contains(&label) {
                labels.push(label);
            }
        }
        labels.join("; ")
    }
}

/// One excluded path below a mount root.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkspaceExclusionTarget {
    relative: WorkspaceRelativePath,
    guest_target: PathBuf,
    kind: WorkspaceExclusionKind,
    present: bool,
    components: Vec<SourceIdentity>,
    sources: Vec<WorkspaceExclusionSource>,
    exceptions: Vec<DirectoryMapping>,
}

impl WorkspaceExclusionTarget {
    pub fn relative(&self) -> &WorkspaceRelativePath {
        &self.relative
    }
    /// Where the excluded path appears in the container.
    pub fn guest_target(&self) -> &Path {
        &self.guest_target
    }
    pub fn kind(&self) -> WorkspaceExclusionKind {
        self.kind
    }
    /// Whether the target existed on the host when planned.
    pub fn present(&self) -> bool {
        self.present
    }
    /// Identities of the existing components below the root, in order
    /// (the target last when present).
    pub fn components(&self) -> &[SourceIdentity] {
        &self.components
    }
    /// Every layer that declared this target, in merge order.
    pub fn sources(&self) -> &[WorkspaceExclusionSource] {
        &self.sources
    }
    /// Explicit overlay mappings that conflict with this target yet are
    /// granted for this launch only: a mapping mounted strictly inside the
    /// target's guest path, or one exposing its host content elsewhere. The
    /// runtime admits exactly these alongside the target, nothing else.
    pub fn exceptions(&self) -> &[DirectoryMapping] {
        &self.exceptions
    }
    fn host_path(&self, root: &Path) -> PathBuf {
        self.relative
            .components()
            .fold(root.to_path_buf(), |p, c| p.join(c))
    }
}

/// The surviving exclusions of one selected mount (never empty).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkspaceExclusionPlan {
    binding: Option<RepoBindingId>,
    host_root: PathBuf,
    guest_root: PathBuf,
    root_identity: SourceIdentity,
    access: WorkspaceAccess,
    targets: Vec<WorkspaceExclusionTarget>,
}

impl WorkspaceExclusionPlan {
    /// The owning binding; `None` for the Default checkout.
    pub fn binding(&self) -> Option<RepoBindingId> {
        self.binding
    }
    pub fn host_root(&self) -> &Path {
        &self.host_root
    }
    pub fn guest_root(&self) -> &Path {
        &self.guest_root
    }
    pub fn root_identity(&self) -> SourceIdentity {
        self.root_identity
    }
    /// The mount's effective access; excluded paths take the same access.
    pub fn access(&self) -> WorkspaceAccess {
        self.access
    }
    /// Targets in merge order, descendants of excluded directories collapsed.
    pub fn targets(&self) -> &[WorkspaceExclusionTarget] {
        &self.targets
    }
    /// The host path a target hides.
    pub fn host_target(&self, target: &WorkspaceExclusionTarget) -> PathBuf {
        target.host_path(&self.host_root)
    }

    /// Recheck, immediately before a create, that the root, every recorded
    /// component, each target's kind and each expected absence are unchanged.
    pub fn verify_sources(&self) -> Result<(), DataError> {
        self.verify_with(&HostExclusionProbe)
            .map_err(DataError::from)
    }

    fn verify_with(
        &self,
        probe: &dyn WorkspaceExclusionProbe,
    ) -> Result<(), WorkspaceExclusionPlanError> {
        let changed =
            |path: PathBuf, reason: String| WorkspaceExclusionPlanError::Changed { path, reason };
        let root = probe
            .root(&self.host_root)
            .map_err(|p| changed(self.host_root.clone(), p.reason))?;
        if root != self.root_identity {
            return Err(changed(
                self.host_root.clone(),
                "the mount root was replaced".into(),
            ));
        }
        for target in &self.targets {
            let path = self.host_target(target);
            let now = probe
                .observe(&self.host_root, &target.relative)
                .map_err(|p| changed(path.clone(), format!("{}: {}", p.at, p.reason)))?;
            let expected = if target.present {
                TargetObservation::Present {
                    kind: target.kind,
                    components: target.components.clone(),
                }
            } else {
                TargetObservation::Missing {
                    components: target.components.clone(),
                }
            };
            if now != expected {
                let reason = match (target.present, now.is_present()) {
                    (false, true) => "the expected absent path now exists",
                    (true, false) => "the path disappeared",
                    _ => "a path component was replaced",
                };
                return Err(changed(path, reason.into()));
            }
        }
        Ok(())
    }
}

/// Stable identity of an effective exclusion set, for container reuse and
/// attach checks. `None` when there are no plans (behavior unchanged).
pub fn workspace_exclusion_identity(plans: &[WorkspaceExclusionPlan]) -> Option<String> {
    if plans.is_empty() {
        return None;
    }
    let mut text = String::from("workspace-exclusions/v1\n");
    for plan in plans {
        text.push_str(&format!(
            "mount {}|{}|{}|{}|{:?}\n",
            plan.binding.map(|b| b.to_string()).unwrap_or_default(),
            plan.host_root.display(),
            plan.guest_root.display(),
            plan.access.as_str(),
            plan.root_identity,
        ));
        for t in &plan.targets {
            text.push_str(&format!(
                "target {}|{}|{}|{:?}\n",
                t.kind.as_str(),
                t.relative,
                t.present,
                t.components
            ));
            for e in &t.exceptions {
                text.push_str(&format!("exception {}\n", e.expression()));
            }
        }
    }
    Some(crate::data::fs::hash::sha256_hex(text))
}

// ─── Warnings ────────────────────────────────────────────────────────────────

/// How a conflict between an overlay and an exclusion was settled.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExclusionDecision {
    /// A direct `-o`/`--overlay` request overrides the exclusion's
    /// conflicting portion for this launch only.
    ExplicitOverride,
    /// A configured overlay was omitted; the exclusion is kept.
    ConfiguredOverlaySkipped,
}

/// One distinct (mount, target, mapping) conflict.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkspaceExclusionWarning {
    binding: Option<RepoBindingId>,
    guest_target: PathBuf,
    host_target: PathBuf,
    kind: WorkspaceExclusionKind,
    sources: Vec<WorkspaceExclusionSource>,
    overlay: DirectoryMapping,
    decision: ExclusionDecision,
}

impl WorkspaceExclusionWarning {
    pub fn binding(&self) -> Option<RepoBindingId> {
        self.binding
    }
    pub fn guest_target(&self) -> &Path {
        &self.guest_target
    }
    pub fn host_target(&self) -> &Path {
        &self.host_target
    }
    pub fn kind(&self) -> WorkspaceExclusionKind {
        self.kind
    }
    pub fn sources(&self) -> &[WorkspaceExclusionSource] {
        &self.sources
    }
    pub fn overlay(&self) -> &DirectoryMapping {
        &self.overlay
    }
    pub fn decision(&self) -> ExclusionDecision {
        self.decision
    }
    /// The user-facing text.
    pub fn message(&self) -> String {
        self.to_string()
    }
}

impl fmt::Display for WorkspaceExclusionWarning {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let what = format!(
            "{} exclusion of {} (host {}; {}: {})",
            self.kind.key(),
            self.guest_target.display(),
            self.host_target.display(),
            if self.sources.len() == 1 {
                "source"
            } else {
                "sources"
            },
            sources_text(&self.sources)
        );
        match self.decision {
            ExclusionDecision::ExplicitOverride => write!(
                f,
                "Overlay {} ({}) overrides the {what} for this launch only; the saved exclusion \
                 still applies to later launches.",
                self.overlay.expression(),
                self.overlay.sources_text()
            ),
            ExclusionDecision::ConfiguredOverlaySkipped => write!(
                f,
                "Skipped configured overlay {} ({}) because it conflicts with the {what}; the \
                 exclusion is kept. Pass the overlay with -o/--overlay to override it for one \
                 launch.",
                self.overlay.expression(),
                self.overlay.sources_text()
            ),
        }
    }
}

/// The result of resolving one launch.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct WorkspaceExclusionResolution {
    plans: Vec<WorkspaceExclusionPlan>,
    directories: Vec<DirectoryMapping>,
    suppressed: Vec<DirectoryMapping>,
    warnings: Vec<WorkspaceExclusionWarning>,
}

impl WorkspaceExclusionResolution {
    /// One plan per selected mount with surviving targets, in mount order.
    pub fn plans(&self) -> &[WorkspaceExclusionPlan] {
        &self.plans
    }
    pub fn into_plans(self) -> Vec<WorkspaceExclusionPlan> {
        self.plans
    }
    /// Surviving directory mappings (identical pairs merged), first order.
    pub fn directories(&self) -> &[DirectoryMapping] {
        &self.directories
    }
    /// Configured mappings omitted because they conflict with an exclusion.
    pub fn suppressed(&self) -> &[DirectoryMapping] {
        &self.suppressed
    }
    pub fn warnings(&self) -> &[WorkspaceExclusionWarning] {
        &self.warnings
    }
    /// Remove suppressed mappings from an existing directory-spec list,
    /// resolving each spec exactly as [`resolve_workspace_exclusions`] did.
    /// Every other spec, and the list order, is kept.
    pub fn retain_surviving(&self, specs: &mut Vec<DirectorySpec>, invoking_cwd: &Path) {
        if self.suppressed.is_empty() {
            return;
        }
        specs.retain(|spec| {
            let key = normalized_pair(spec, invoking_cwd);
            !self.suppressed.iter().any(|m| {
                (m.host.as_path(), m.guest.as_path()) == (key.0.as_path(), key.1.as_path())
            })
        });
    }
    /// Send each warning once at [`MessageLevel::Warning`].
    pub fn report_warnings(&self, sink: &mut dyn UserMessageSink) {
        for warning in &self.warnings {
            sink.write_message(UserMessage {
                level: MessageLevel::Warning,
                text: warning.message(),
            });
        }
    }
}

// ─── Resolution ──────────────────────────────────────────────────────────────

/// Everything one launch's resolution needs.
#[derive(Debug, Clone, Copy)]
pub struct WorkspaceExclusionRequest<'a> {
    pub declarations: &'a WorkspaceExclusionDeclarations,
    /// The mounts this launch renders, after repository selection.
    pub mounts: &'a [WorkspaceExclusionMount],
    /// Collected overlay declarations with their sources.
    pub overlays: &'a [SourcedOverlay],
    /// The invoking working directory relative host sources resolve against.
    pub invoking_cwd: &'a Path,
}

/// Resolve one launch against the host filesystem.
pub fn resolve_workspace_exclusions(
    request: WorkspaceExclusionRequest<'_>,
) -> Result<WorkspaceExclusionResolution, WorkspaceExclusionPlanError> {
    resolve_workspace_exclusions_with(request, &HostExclusionProbe)
}

/// Resolve one launch with an explicit probe.
pub fn resolve_workspace_exclusions_with(
    request: WorkspaceExclusionRequest<'_>,
    probe: &dyn WorkspaceExclusionProbe,
) -> Result<WorkspaceExclusionResolution, WorkspaceExclusionPlanError> {
    let mappings = merge_mappings(request.overlays, request.invoking_cwd);
    let mut plans = Vec::new();
    if !request.declarations.is_empty() {
        for mount in request.mounts {
            if let Some(plan) = plan_mount(request.declarations, mount, probe)? {
                plans.push(plan);
            }
        }
    }
    if plans.is_empty() {
        return Ok(WorkspaceExclusionResolution {
            directories: mappings,
            ..Default::default()
        });
    }
    resolve_conflicts(plans, mappings)
}

struct Draft {
    relative: WorkspaceRelativePath,
    kind: WorkspaceExclusionKind,
    sources: Vec<WorkspaceExclusionSource>,
    observation: Option<TargetObservation>,
}

fn observe(
    probe: &dyn WorkspaceExclusionProbe,
    mount: &WorkspaceExclusionMount,
    kind: WorkspaceExclusionKind,
    relative: &WorkspaceRelativePath,
    source: &WorkspaceExclusionSource,
) -> Result<TargetObservation, WorkspaceExclusionPlanError> {
    probe
        .observe(&mount.host_root, relative)
        .map_err(|ProbeProblem { at, reason }| {
            declaration_error(
                kind,
                relative,
                source,
                format!(
                    "{at} under {} {reason}",
                    mount.describe(),
                    at = if at.is_empty() { "the mount root" } else { &at }
                ),
            )
        })
}

fn add_entry(
    mount: &WorkspaceExclusionMount,
    drafts: &mut Vec<Draft>,
    kind: WorkspaceExclusionKind,
    relative: &WorkspaceRelativePath,
    source: &WorkspaceExclusionSource,
    observation: Option<TargetObservation>,
) -> Result<(), WorkspaceExclusionPlanError> {
    if let Some(existing) = drafts.iter_mut().find(|d| d.relative == *relative) {
        if existing.kind != kind {
            return Err(declaration_error(
                kind,
                relative,
                source,
                format!(
                    "already excluded as a {} under {} by {}; a path is a file or a directory, not both",
                    existing.kind.as_str(),
                    mount.describe(),
                    sources_text(&existing.sources)
                ),
            ));
        }
        if !existing.sources.contains(source) {
            existing.sources.push(source.clone());
        }
        if existing.observation.is_none() {
            existing.observation = observation;
        }
        return Ok(());
    }
    drafts.push(Draft {
        relative: relative.clone(),
        kind,
        sources: vec![source.clone()],
        observation,
    });
    Ok(())
}

fn plan_mount(
    declarations: &WorkspaceExclusionDeclarations,
    mount: &WorkspaceExclusionMount,
    probe: &dyn WorkspaceExclusionProbe,
) -> Result<Option<WorkspaceExclusionPlan>, WorkspaceExclusionPlanError> {
    let mut drafts: Vec<Draft> = Vec::new();
    // 1. Global: only where the path really is in this mount.
    if let Some(global) = &declarations.global {
        for (kind, relative) in global.all() {
            let observation = observe(probe, mount, kind, relative, &global.source)?;
            if observation.is_present() {
                add_entry(
                    mount,
                    &mut drafts,
                    kind,
                    relative,
                    &global.source,
                    Some(observation),
                )?;
            }
        }
    }
    // 2. The owning repository's own file, then 3. project, task, env, --set.
    for layer in declarations
        .repo(mount.binding)
        .into_iter()
        .chain(&declarations.shared)
    {
        for (kind, relative) in layer.all() {
            add_entry(mount, &mut drafts, kind, relative, &layer.source, None)?;
        }
    }
    if drafts.is_empty() {
        return Ok(None);
    }
    if !is_normalized_guest_path(&mount.guest_root) {
        return Err(WorkspaceExclusionPlanError::Mount {
            host_root: mount.host_root.clone(),
            reason: format!(
                "guest root {} is not a normalized Linux path",
                mount.guest_root.display()
            ),
        });
    }
    // A file cannot contain another target: refuse before collapsing.
    for file in drafts
        .iter()
        .filter(|d| d.kind == WorkspaceExclusionKind::File)
    {
        if let Some(inner) = drafts
            .iter()
            .find(|d| d.relative != file.relative && file.relative.covers(&d.relative))
        {
            return Err(declaration_error(
                inner.kind,
                &inner.relative,
                &inner.sources[0],
                format!(
                    "lies inside `{}`, which is excluded as a file by {}",
                    file.relative,
                    sources_text(&file.sources)
                ),
            ));
        }
    }
    // Validate every declaration before collapsing redundant descendants. A
    // covering directory must not hide a kind mismatch or an unsafe link.
    for draft in &mut drafts {
        if draft.observation.is_none() {
            draft.observation = Some(observe(
                probe,
                mount,
                draft.kind,
                &draft.relative,
                &draft.sources[0],
            )?);
        }
        if let Some(TargetObservation::Present { kind, .. }) = &draft.observation {
            if *kind != draft.kind {
                return Err(declaration_error(
                    draft.kind,
                    &draft.relative,
                    &draft.sources[0],
                    format!(
                        "is a {} under {}, not a {}",
                        kind.as_str(),
                        mount.describe(),
                        draft.kind.as_str()
                    ),
                ));
            }
        }
    }
    // Collapse descendants covered by an excluded directory.
    let covering: Vec<WorkspaceRelativePath> = drafts
        .iter()
        .filter(|d| d.kind == WorkspaceExclusionKind::Directory)
        .map(|d| d.relative.clone())
        .collect();
    drafts.retain(|d| {
        !covering
            .iter()
            .any(|dir| *dir != d.relative && dir.covers(&d.relative))
    });
    // Ambiguous aliases (for example host case variants): one existing
    // object named by two targets, or reached through another target.
    for (i, draft) in drafts.iter().enumerate() {
        let Some(TargetObservation::Present { components, .. }) = &draft.observation else {
            continue;
        };
        let leaf = components.last().expect("present target has components");
        for (j, other) in drafts.iter().enumerate() {
            if i == j {
                continue;
            }
            let other_components = other
                .observation
                .as_ref()
                .map(TargetObservation::components)
                .unwrap_or_default();
            if other_components.contains(leaf) {
                return Err(declaration_error(
                    other.kind,
                    &other.relative,
                    &other.sources[0],
                    format!(
                        "names the same host object as `{}` ({}); list one spelling",
                        draft.relative,
                        sources_text(&draft.sources)
                    ),
                ));
            }
        }
    }
    let root_identity =
        probe
            .root(&mount.host_root)
            .map_err(|p| WorkspaceExclusionPlanError::Mount {
                host_root: mount.host_root.clone(),
                reason: p.reason,
            })?;
    let targets = drafts
        .into_iter()
        .map(|d| {
            let observation = d.observation.expect("observed above");
            WorkspaceExclusionTarget {
                guest_target: guest_join(&mount.guest_root, &d.relative),
                present: observation.is_present(),
                components: observation.components().to_vec(),
                relative: d.relative,
                kind: d.kind,
                sources: d.sources,
                exceptions: Vec::new(),
            }
        })
        .collect();
    Ok(Some(WorkspaceExclusionPlan {
        binding: mount.binding,
        host_root: mount.host_root.clone(),
        guest_root: mount.guest_root.clone(),
        root_identity,
        access: mount.access,
        targets,
    }))
}

/// Join with Linux separators whatever the host.
fn guest_join(root: &Path, relative: &WorkspaceRelativePath) -> PathBuf {
    let root = root.to_string_lossy();
    PathBuf::from(format!("{}/{}", root.trim_end_matches('/'), relative))
}

// ─── Overlay conflicts ───────────────────────────────────────────────────────

/// Normalize a directory spec: absolute host source against the invoking
/// working directory, `.`/`..` collapsed and links resolved where they
/// exist; guest destination collapsed with Linux rules.
fn normalized_pair(spec: &DirectorySpec, invoking_cwd: &Path) -> (PathBuf, PathBuf) {
    let absolute = OverlayPathResolver::make_absolute_with_cwd(&spec.host, invoking_cwd);
    (
        OverlayPathResolver::canonicalize_lossy(&absolute),
        normalize_guest(&spec.container),
    )
}

fn normalize_guest(guest: &str) -> PathBuf {
    let mut parts: Vec<&str> = Vec::new();
    for part in guest.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                parts.pop();
            }
            other => parts.push(other),
        }
    }
    PathBuf::from(format!("/{}", parts.join("/")))
}

fn merge_mappings(overlays: &[SourcedOverlay], invoking_cwd: &Path) -> Vec<DirectoryMapping> {
    let mut out: Vec<DirectoryMapping> = Vec::new();
    for declaration in overlays {
        let TypedOverlay::Directory(spec) = &declaration.overlay else {
            continue;
        };
        let (host, guest) = normalized_pair(spec, invoking_cwd);
        if let Some(existing) = out.iter_mut().find(|m| m.host == host && m.guest == guest) {
            if spec.permission == OverlayPermission::ReadOnly {
                existing.permission = OverlayPermission::ReadOnly;
            }
            for origin in &declaration.sources {
                if !existing.sources.contains(origin) {
                    existing.sources.push(origin.clone());
                }
            }
        } else {
            out.push(DirectoryMapping {
                host,
                guest,
                permission: spec.permission,
                sources: declaration.sources.clone(),
            });
        }
    }
    out
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Relation {
    None,
    /// The mapping side equals the target or contains it.
    Covers,
    /// The mapping side lies strictly inside the target.
    Inside,
}

/// Hosts with case-insensitive default filesystems compare case-blind.
fn host_component_eq(a: &std::ffi::OsStr, b: &std::ffi::OsStr) -> bool {
    if cfg!(any(target_os = "macos", windows)) {
        a.to_string_lossy()
            .eq_ignore_ascii_case(&b.to_string_lossy())
    } else {
        a == b
    }
}

fn host_starts_with(path: &Path, base: &Path) -> bool {
    let mut path = path.components();
    for base in base.components() {
        match path.next() {
            Some(c) if host_component_eq(c.as_os_str(), base.as_os_str()) => {}
            _ => return false,
        }
    }
    true
}

fn relation(
    mapping: &[&Path],
    target: &[PathBuf],
    starts_with: fn(&Path, &Path) -> bool,
) -> Relation {
    if mapping
        .iter()
        .any(|m| target.iter().any(|t| starts_with(t, m)))
    {
        Relation::Covers
    } else if mapping
        .iter()
        .any(|m| target.iter().any(|t| starts_with(m, t)))
    {
        Relation::Inside
    } else {
        Relation::None
    }
}

fn guest_starts_with(path: &Path, base: &Path) -> bool {
    let path = path.to_string_lossy();
    let base = base.to_string_lossy();
    let base = base.trim_end_matches('/');
    base.is_empty()
        || path == base
        || (path.starts_with(base) && path.as_bytes().get(base.len()) == Some(&b'/'))
}

struct Conflict {
    host: Relation,
    guest: Relation,
}

fn conflict(
    mapping: &DirectoryMapping,
    plan: &WorkspaceExclusionPlan,
    target: &WorkspaceExclusionTarget,
) -> Option<Conflict> {
    let lexical_host = plan.host_target(target);
    let canonical_host =
        target.host_path(&OverlayPathResolver::canonicalize_lossy(&plan.host_root));
    let hosts = [lexical_host, canonical_host];
    let host = relation(&[&mapping.host], &hosts, host_starts_with);
    let guest = relation(
        &[&mapping.guest],
        std::slice::from_ref(&target.guest_target),
        guest_starts_with,
    );
    (host != Relation::None || guest != Relation::None).then_some(Conflict { host, guest })
}

fn resolve_conflicts(
    mut plans: Vec<WorkspaceExclusionPlan>,
    mappings: Vec<DirectoryMapping>,
) -> Result<WorkspaceExclusionResolution, WorkspaceExclusionPlanError> {
    let original = plans.clone();
    let mut warnings = Vec::new();
    let mut directories = Vec::new();
    let mut suppressed = Vec::new();
    // Targets an explicit mapping overrides entirely, by (plan, target).
    let mut overridden: Vec<(usize, usize)> = Vec::new();
    for mapping in mappings {
        let explicit = mapping.is_explicit();
        let mut conflicted = false;
        for (p, plan) in original.iter().enumerate() {
            for (t, target) in plan.targets.iter().enumerate() {
                let Some(found) = conflict(&mapping, plan, target) else {
                    continue;
                };
                conflicted = true;
                warnings.push(WorkspaceExclusionWarning {
                    binding: plan.binding,
                    guest_target: target.guest_target.clone(),
                    host_target: plan.host_target(target),
                    kind: target.kind,
                    sources: target.sources.clone(),
                    overlay: mapping.clone(),
                    decision: if explicit {
                        ExclusionDecision::ExplicitOverride
                    } else {
                        ExclusionDecision::ConfiguredOverlaySkipped
                    },
                });
                if !explicit {
                    continue;
                }
                if found.guest == Relation::Covers {
                    // The mapping replaces the whole target's guest view.
                    if !overridden.contains(&(p, t)) {
                        overridden.push((p, t));
                    }
                    continue;
                }
                if found.guest == Relation::Inside && target.kind == WorkspaceExclusionKind::File {
                    return Err(WorkspaceExclusionPlanError::Overlay {
                        overlay: mapping.expression(),
                        kind: target.kind.as_str(),
                        target: target.guest_target.clone(),
                        reason: "a file has no paths inside it".into(),
                    });
                }
                debug_assert!(found.guest != Relation::None || found.host != Relation::None);
                // Keep the shadow; authorize exactly this mapping beside it.
                let exceptions = &mut plans[p].targets[t].exceptions;
                if !exceptions.contains(&mapping) {
                    exceptions.push(mapping.clone());
                }
            }
        }
        if conflicted && !explicit {
            suppressed.push(mapping);
        } else {
            directories.push(mapping);
        }
    }
    // Drop wholly overridden targets (their exceptions are moot) and any
    // plan left without targets.
    for (p, plan) in plans.iter_mut().enumerate() {
        let mut index = 0;
        plan.targets.retain(|_| {
            let keep = !overridden.contains(&(p, index));
            index += 1;
            keep
        });
    }
    plans.retain(|plan| !plan.targets.is_empty());
    // Recheck: every surviving mapping that still touches a surviving
    // target is one of that target's exact exceptions.
    for plan in &plans {
        for target in &plan.targets {
            for mapping in &directories {
                if conflict(mapping, plan, target).is_some() && !target.exceptions.contains(mapping)
                {
                    return Err(WorkspaceExclusionPlanError::Overlay {
                        overlay: mapping.expression(),
                        kind: target.kind.as_str(),
                        target: target.guest_target.clone(),
                        reason: "the mapping would expose or cover the exclusion".into(),
                    });
                }
            }
        }
    }
    Ok(WorkspaceExclusionResolution {
        plans,
        directories,
        suppressed,
        warnings,
    })
}

#[cfg(test)]
mod tests;
