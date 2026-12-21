//! Immutable invocation workspace and narrowed per-container launch view.
use super::*;
use crate::data::{mount_authority::MountAuthority, workspace::WorkspaceAccess};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MountedRepo {
    pub binding: RepoBindingId,
    pub slug: RepoSlug,
    pub host_path: PathBuf,
    pub original_root: PathBuf,
    pub guest_path: PathBuf,
    pub access: WorkspaceAccess,
    pub authority: MountAuthority,
    pub git_dirs: Vec<PathBuf>,
    pub is_git: bool,
    pub is_primary: bool,
    /// The protected Git view of this repository's checkout at its guest
    /// path and access (WI 0148). `None`: no Git view (not a Git checkout,
    /// or a pointer this binding does not authorize). Derived from the
    /// checkout and the authority's Git directories, never from a guest.
    pub git: Option<crate::data::git_layout::ProtectedGitMounts>,
}
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProjectSetupMount {
    pub host_path: PathBuf,
    pub guest_path: PathBuf,
    pub access: WorkspaceAccess,
    pub authority: MountAuthority,
    pub config_guest_path: PathBuf,
    pub base_dockerfile_guest_path: PathBuf,
    pub agent_dockerfile_guest_path: Option<PathBuf>,
}
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedProjectWorkspace {
    pin: ProjectPin,
    repos: Vec<MountedRepo>,
    setup: Option<ProjectSetupMount>,
    access: WorkspaceAccess,
    cwd: PathBuf,
    digest: String,
    sources: Vec<(
        PathBuf,
        Option<crate::data::mount_authority::SourceIdentity>,
    )>,
    /// Image identities recorded by the first container of this invocation
    /// that used each image reference; shared by every clone of the plan.
    image_pins: ImagePins,
    /// Bindings a per-step view (`step_view`) does not mount, with their
    /// invocation paths. Empty for the invocation plan. Never persisted: they
    /// stay authorized and identity-checked, and no mount may re-enter them.
    omitted: Vec<MountedRepo>,
    checkouts: Vec<RepoCheckout>,
}

/// The image revision each image reference resolved to when an invocation
/// first used it (behaviour review F02). Every later container of the same
/// invocation (steps, retries, setup/teardown, leaders) must find the same
/// identity, so a rebuild from another tab cannot change the image of a
/// running workflow; such a launch is refused instead. Never persisted; not
/// part of plan equality.
#[derive(Debug, Clone, Default)]
pub struct ImagePins(std::sync::Arc<std::sync::Mutex<std::collections::BTreeMap<String, String>>>);
impl PartialEq for ImagePins {
    fn eq(&self, _: &Self) -> bool {
        true
    }
}
impl Eq for ImagePins {}
impl ImagePins {
    /// Record `id` for `image` on first use; refuse a different identity later.
    pub fn check(&self, image: &str, id: &str) -> Result<(), ProjectWorkspaceError> {
        let mut pins = self.0.lock().unwrap_or_else(|p| p.into_inner());
        match pins.get(image) {
            Some(pinned) if pinned != id => Err(ProjectWorkspaceError::ImageChanged {
                image: image.to_string(),
            }),
            Some(_) => Ok(()),
            None => {
                pins.insert(image.to_string(), id.to_string());
                Ok(())
            }
        }
    }
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RepoCheckout {
    pub binding: RepoBindingId,
    pub original_root: PathBuf,
    pub run_checkout: PathBuf,
    pub branch: String,
    pub base: Option<String>,
    pub git_common_dir: PathBuf,
    pub created_by_run: bool,
}
pub struct ProjectWorkspaceInput<'a> {
    pub pin: &'a ProjectPin,
    pub access: WorkspaceAccess,
    pub project_dockerfile_override: Option<&'a Path>,
    pub agent: Option<&'a str>,
    pub other_guest_paths: &'a [PathBuf],
}
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ProjectWorkspaceError {
    #[error("project destinations overlap: {a}, {b}")]
    DestinationConflict { a: String, b: String },
    #[error("overlay {overlay} hides project mount {mount}")]
    OverlayHidesMount { overlay: PathBuf, mount: PathBuf },
    #[error("project host roots overlap: {a}, {b}")]
    HostOverlap { a: PathBuf, b: PathBuf },
    #[error("subdirectory outside binding: {subdir}")]
    SubdirOutsideBinding { subdir: String },
    #[error("Dockerfile outside selected setup: {path}")]
    SetupDockerfileOutsideProject { path: PathBuf },
    #[error("unknown project binding: {0}")]
    UnknownBinding(RepoBindingId),
    #[error("invalid/unavailable project workspace: {0}")]
    Persisted(String),
    #[error(
        "image {image} changed while this invocation was running; rerun it to use the new image"
    )]
    ImageChanged { image: String },
    /// A per-entry repository selection that cannot form a launch view.
    #[error("{0}")]
    RepoScope(String),
    /// A repository checkout without a supported protected Git view.
    #[error("unsupported Git layout for {path}: {reason}")]
    UnsupportedGitLayout { path: PathBuf, reason: String },
    /// Exclusion plans that do not belong to this launch view.
    #[error("workspace exclusion plan does not match this launch view: {reason}")]
    WorkspaceExclusionMismatch { reason: String },
    /// A saved plan recorded without (or with another) Git protection.
    #[error("saved run was created without the current Git metadata protection; stop and recreate it (the checkout at {checkout} is kept)")]
    GitProtectionChanged { checkout: PathBuf },
}
impl ResolvedProjectWorkspace {
    pub fn build(input: ProjectWorkspaceInput<'_>) -> Result<Self, ProjectWorkspaceError> {
        input.pin.validate().map_err(invalid)?;
        let pin = input.pin.clone();
        let repos = pin
            .bindings
            .iter()
            .map(|b| MountedRepo {
                binding: b.id,
                slug: b.slug.clone(),
                host_path: b.host_root.clone(),
                original_root: b.host_root.clone(),
                guest_path: super::paths::repo_guest_path(&b.slug),
                access: input.access,
                authority: b.authority.clone(),
                git_dirs: b.authority.git_dirs().to_vec(),
                is_git: b.is_git,
                is_primary: b.id == pin.primary,
                git: None,
            })
            .collect::<Vec<_>>();
        let mut repos = repos;
        for repo in &mut repos {
            repo.git = derive_git(repo)?;
        }
        let primary = repos
            .iter()
            .find(|r| r.is_primary)
            .ok_or_else(|| invalid("missing primary"))?;
        let cwd = pin.subdir.as_ref().map_or_else(
            || primary.guest_path.clone(),
            |subdir| super::paths::guest_path_join(&primary.guest_path, Path::new(subdir)),
        );
        let setup = if pin.setup_source == SetupSource::Project {
            let root = pin.setup_root.path();
            let authority = MountAuthority::project_setup(
                root.parent().ok_or_else(|| invalid("setup parent"))?,
                pin.dir_name.as_str(),
            )
            .map_err(invalid)?;
            // Windows canonical paths carry a verbatim prefix even when the
            // pin's ordinary absolute path names the same directory.
            if authority.root() != crate::data::mount_authority::canonical(root).map_err(invalid)? {
                return Err(invalid("setup canonical root mismatch"));
            }
            let base = input
                .project_dockerfile_override
                .unwrap_or(Path::new("Dockerfile.dev"));
            let base = if base.is_absolute() {
                base.to_path_buf()
            } else {
                root.join(base)
            };
            let relative = base.strip_prefix(root).map_err(|_| {
                ProjectWorkspaceError::SetupDockerfileOutsideProject { path: base.clone() }
            })?;
            normal_relative(relative)?;
            let guest = PathBuf::from("/awman/project");
            let agent = input.agent.map(agent_dockerfile).transpose()?;
            Some(ProjectSetupMount {
                host_path: root.to_path_buf(),
                guest_path: guest.clone(),
                access: input.access,
                authority,
                config_guest_path: super::paths::guest_path_join(&guest, Path::new("config.json")),
                base_dockerfile_guest_path: super::paths::guest_path_join(&guest, relative),
                agent_dockerfile_guest_path: agent
                    .map(|p| super::paths::guest_path_join(&guest, &p)),
            })
        } else {
            None
        };
        let mut plan = Self {
            digest: pin.binding_set_digest(),
            pin,
            repos,
            setup,
            access: input.access,
            cwd,
            sources: Vec::new(),
            image_pins: ImagePins::default(),
            omitted: Vec::new(),
            checkouts: Vec::new(),
        };
        plan.validate_layout(input.other_guest_paths)?;
        plan.capture_sources()?;
        Ok(plan)
    }

    fn capture_sources(&mut self) -> Result<(), ProjectWorkspaceError> {
        self.sources = self
            .repos
            .iter()
            .flat_map(|r| {
                std::iter::once(r.host_path.clone())
                    .chain(r.git_dirs.clone())
                    .chain(std::iter::once(r.original_root.clone()))
                    .chain(
                        r.git
                            .iter()
                            .flat_map(|g| g.mounts().iter().map(|m| m.host().to_path_buf())),
                    )
            })
            .chain(self.setup.iter().map(|s| s.host_path.clone()))
            .map(|p| {
                let identity =
                    crate::data::mount_authority::SourceIdentity::of(&p).map_err(invalid)?;
                if identity.is_none() {
                    return Err(invalid(
                        "project mount identity unavailable on this platform",
                    ));
                }
                Ok((p, identity))
            })
            .collect::<Result<_, _>>()?;
        Ok(())
    }

    pub fn pin(&self) -> &ProjectPin {
        &self.pin
    }

    /// Recheck every original and runtime source, including inode identity, before runtime create.
    pub fn verify_sources(&self) -> Result<(), ProjectWorkspaceError> {
        for b in &self.pin.bindings {
            b.authority.check_workspace(&b.host_root).map_err(invalid)?;
        }
        for r in &self.repos {
            directory_access(&r.host_path, r.access)?;
            if !r.access.is_read_only()
                && std::fs::metadata(&r.host_path)
                    .map_err(invalid)?
                    .permissions()
                    .readonly()
            {
                return Err(invalid("required writable repository is not writable"));
            }
            r.authority.check_workspace(&r.host_path).map_err(invalid)?;
            for g in &r.git_dirs {
                r.authority.check_git_mount(g, g).map_err(invalid)?;
            }
        }
        if let Some(s) = &self.setup {
            directory_access(&s.host_path, s.access)?;
            if !s.access.is_read_only()
                && std::fs::metadata(&s.host_path)
                    .map_err(invalid)?
                    .permissions()
                    .readonly()
            {
                return Err(invalid("required writable project setup is not writable"));
            }
            let a = MountAuthority::project_setup(
                s.host_path
                    .parent()
                    .ok_or_else(|| invalid("setup parent"))?,
                self.pin.dir_name.as_str(),
            )
            .map_err(invalid)?;
            if a != s.authority {
                return Err(invalid("setup authority changed"));
            }
        }
        for (path, identity) in &self.sources {
            if crate::data::mount_authority::SourceIdentity::of(path).map_err(invalid)? != *identity
            {
                return Err(invalid("project source identity changed"));
            }
        }
        // A narrowed view keeps every binding authorized and identity-checked
        // even though it does not mount it.
        for r in &self.omitted {
            r.authority.check_workspace(&r.host_path).map_err(invalid)?;
            for g in &r.git_dirs {
                r.authority.check_git_mount(g, g).map_err(invalid)?;
            }
        }
        if let (Some(subdir), Some(primary)) = (&self.pin.subdir, self.mounted_primary()) {
            let root = &primary.host_path;
            let actual = std::fs::canonicalize(root.join(subdir)).map_err(invalid)?;
            if !actual.starts_with(root) || !actual.is_dir() {
                return Err(ProjectWorkspaceError::SubdirOutsideBinding {
                    subdir: subdir.clone(),
                });
            }
        }
        Ok(())
    }

    /// The create-time guard: every binding's authority, mounted or omitted
    /// by this view, plus the setup folder and every captured source identity.
    pub fn mount_guard(&self) -> crate::data::mount_authority::MountSourceGuard {
        let mut authorities = self
            .mounted_primary()
            .into_iter()
            .chain(self.repos.iter().filter(|r| !r.is_primary))
            .chain(self.omitted.iter())
            .map(|r| r.authority.clone());
        let authority = authorities.next().expect("validated plan has a repository");
        crate::data::mount_authority::MountSourceGuard {
            authority,
            additional: authorities
                .chain(self.setup.iter().map(|s| s.authority.clone()))
                .collect(),
            sources: self.sources.clone(),
        }
    }

    pub fn validate_layout(&self, other: &[PathBuf]) -> Result<(), ProjectWorkspaceError> {
        #[cfg(windows)]
        if self.repos.iter().any(|repo| {
            !repo.git_dirs.is_empty()
                || repo.git.as_ref().is_some_and(|g| {
                    g.layout().kind() == crate::data::git_layout::CheckoutKind::Linked
                })
        }) {
            return Err(invalid(
                "named-project Git metadata mounts are unsupported on Windows",
            ));
        }
        // Each repository contributes its workspace mount and its protected
        // Git plan (never its raw Git directories). Overlaps are admitted
        // only between mounts of one repository's own plan (WI 0148); two
        // bindings sharing a common directory still overlap and are refused.
        let mounts: Vec<LayoutMount<'_>> = self
            .repos
            .iter()
            .enumerate()
            .flat_map(|(i, r)| {
                std::iter::once(LayoutMount {
                    host: &r.host_path,
                    guest: &r.guest_path,
                    permission: permission_of(r.access),
                    owner: Some(i),
                })
                .chain(r.git.iter().flat_map(move |g| {
                    g.mounts().iter().map(move |m| LayoutMount {
                        host: m.host(),
                        guest: m.guest(),
                        permission: m.permission(),
                        owner: Some(i),
                    })
                }))
            })
            .chain(self.setup.iter().map(|s| LayoutMount {
                host: &s.host_path,
                guest: &s.guest_path,
                permission: permission_of(s.access),
                owner: None,
            }))
            .collect();
        let admitted = |a: &LayoutMount<'_>, b: &LayoutMount<'_>| match (a.owner, b.owner) {
            (Some(i), Some(j)) if i == j => self.repos[i]
                .git
                .as_ref()
                .is_some_and(|g| g.allows_pair(a.as_ref(), b.as_ref())),
            _ => false,
        };
        for (i, entry) in mounts.iter().enumerate() {
            let (host, guest) = (entry.host, entry.guest);
            normal_host_absolute(host)?;
            normal_guest_absolute(guest)?;
            for later in mounts.iter().skip(i + 1) {
                let (h, g) = (later.host, later.guest);
                if admitted(entry, later) {
                    continue;
                }
                if overlaps(host, h) {
                    return Err(ProjectWorkspaceError::HostOverlap {
                        a: host.to_path_buf(),
                        b: h.to_path_buf(),
                    });
                }
                if overlaps(guest, g) {
                    return Err(ProjectWorkspaceError::DestinationConflict {
                        a: guest.display().to_string(),
                        b: g.display().to_string(),
                    });
                }
            }
            for overlay in other {
                normal_guest_absolute(overlay)?;
                if overlaps(guest, overlay) {
                    return Err(ProjectWorkspaceError::OverlayHidesMount {
                        overlay: overlay.clone(),
                        mount: guest.to_path_buf(),
                    });
                }
            }
        }
        Ok(())
    }

    /// Every repository's protected Git plan, in binding order (WI 0148).
    pub fn git_plans(&self) -> Vec<&crate::data::git_layout::ProtectedGitMounts> {
        self.repos.iter().filter_map(|r| r.git.as_ref()).collect()
    }

    /// The protection identity of this plan's mounted repositories.
    pub fn git_protection_identity(&self) -> String {
        crate::data::git_layout::git_protection_identity(
            &self.git_plans().into_iter().cloned().collect::<Vec<_>>(),
        )
    }
    pub fn project_id(&self) -> ProjectId {
        self.pin.project_id
    }
    pub fn project_name(&self) -> &ProjectName {
        &self.pin.name
    }
    pub fn config_revision(&self) -> &ProjectRevision {
        &self.pin.config_revision
    }
    pub fn setup_source(&self) -> SetupSource {
        self.pin.setup_source
    }
    pub fn repos(&self) -> &[MountedRepo] {
        &self.repos
    }
    /// The repository mounts this plan or view renders (never omitted
    /// bindings or the setup mount), for exclusion resolution.
    pub fn exclusion_mounts(&self) -> Vec<crate::data::workspace::WorkspaceExclusionMount> {
        self.repos
            .iter()
            .map(|r| {
                crate::data::workspace::WorkspaceExclusionMount::repository(
                    r.binding,
                    &r.host_path,
                    &r.guest_path,
                    r.access,
                )
            })
            .collect()
    }
    pub fn primary(&self) -> &MountedRepo {
        self.repos
            .iter()
            .find(|r| r.is_primary)
            .expect("validated plan primary")
    }
    /// The primary repository when this plan mounts it (always for the
    /// invocation plan; not for a step view that omits it).
    pub fn mounted_primary(&self) -> Option<&MountedRepo> {
        self.repos.iter().find(|r| r.is_primary)
    }
    /// The primary binding's slug, whether or not this view mounts it.
    pub fn primary_slug(&self) -> &RepoSlug {
        &self.pin.primary_binding().slug
    }
    /// The primary's stable guest path, whether or not this view mounts it.
    pub fn primary_guest_path(&self) -> PathBuf {
        super::paths::repo_guest_path(self.primary_slug())
    }
    /// Bindings this view does not mount. Empty for the invocation plan.
    pub fn omitted(&self) -> &[MountedRepo] {
        &self.omitted
    }
    /// The identity of the mounted set: the binding digest for a full plan,
    /// otherwise a digest of it and the mounted binding ids, in order.
    pub fn mount_set_digest(&self) -> String {
        if self.omitted.is_empty() {
            return self.digest.clone();
        }
        crate::data::fs::hash::sha256_hex(
            serde_json::to_vec(&(
                &self.digest,
                self.repos.iter().map(|r| r.binding).collect::<Vec<_>>(),
            ))
            .expect("digest input serializes"),
        )
    }

    /// The plan one workflow entry launches with, and its working directory.
    ///
    /// `access` read-only narrows every mounted repository and the setup
    /// mount. `repo` selects the working directory (absent: the primary's,
    /// including a pinned subdirectory). `repos` keeps only the listed
    /// bindings, in binding order; the others move to [`Self::omitted`] and
    /// stay authorized. The pin, digest, sources, setup and image pins are
    /// unchanged. The returned working directory is `None` only when it is
    /// the plan's primary working directory, exactly as before `repos`.
    ///
    /// The selection rules repeat `Workflow::validate_repo_selectors` so an
    /// invalid view can never be built, whoever calls this.
    pub fn step_view(
        &self,
        repo: Option<&str>,
        repos: Option<&[String]>,
        access: WorkspaceAccess,
    ) -> Result<(Self, Option<PathBuf>), ProjectWorkspaceError> {
        let scope = |message: String| ProjectWorkspaceError::RepoScope(message);
        if !self.omitted.is_empty() {
            return Err(scope("a step view cannot be narrowed again".into()));
        }
        let mut next = if access.is_read_only() && !self.access.is_read_only() {
            self.restricted_to(WorkspaceAccess::ReadOnly)
        } else {
            self.clone()
        };
        let find = |slug: &str| {
            next.repos
                .iter()
                .find(|r| r.slug.as_str().eq_ignore_ascii_case(slug))
        };
        let bound = next
            .repos
            .iter()
            .map(|r| r.slug.as_str())
            .collect::<Vec<_>>()
            .join(", ");
        let cwd_repo = match repo {
            None => None,
            Some(slug) => Some(
                find(slug)
                    .ok_or_else(|| {
                        scope(format!(
                            "unknown project repository `{slug}` (bound: {bound})"
                        ))
                    })?
                    .binding,
            ),
        };
        let Some(repos) = repos else {
            let cwd = cwd_repo.map(|binding| {
                next.repos
                    .iter()
                    .find(|r| r.binding == binding)
                    .expect("found above")
                    .guest_path
                    .clone()
            });
            return Ok((next, cwd));
        };
        if repos.is_empty() {
            return Err(scope(
                "`repos` must name at least one project repository; omit it to mount all".into(),
            ));
        }
        let list = repos.join(", ");
        let mut selected = Vec::with_capacity(repos.len());
        for (i, slug) in repos.iter().enumerate() {
            if repos[..i].iter().any(|s| s.eq_ignore_ascii_case(slug)) {
                return Err(scope(format!(
                    "`repos` lists repository `{slug}` more than once"
                )));
            }
            selected.push(
                find(slug)
                    .ok_or_else(|| {
                        scope(format!(
                            "unknown project repository `{slug}` in `repos` (bound: {bound})"
                        ))
                    })?
                    .binding,
            );
        }
        match cwd_repo {
            Some(binding) if !selected.contains(&binding) => {
                return Err(scope(format!(
                    "`repo = \"{}\"` is not in `repos` ({list}); the working-directory repository must be mounted",
                    repo.unwrap_or_default()
                )));
            }
            None if !selected.contains(&self.pin.primary) => {
                return Err(scope(format!(
                    "`repos` ({list}) omits the primary repository `{}`, which is the working directory when `repo` is absent; add `repo` or include it",
                    self.primary_slug()
                )));
            }
            _ => {}
        }
        let (kept, omitted): (Vec<_>, Vec<_>) = std::mem::take(&mut next.repos)
            .into_iter()
            .partition(|r| selected.contains(&r.binding));
        next.repos = kept;
        next.omitted = omitted;
        let cwd = cwd_repo.map(|binding| {
            next.repos
                .iter()
                .find(|r| r.binding == binding)
                .expect("selected above")
                .guest_path
                .clone()
        });
        // The plan's own working directory must lie inside the view; without
        // the primary it is the selected repository's root.
        if next.mounted_primary().is_none() {
            next.cwd = cwd.clone().expect("cwd repository is selected");
        }
        Ok((next, cwd))
    }
    pub fn repo_by_slug(&self, slug: &str) -> Option<&MountedRepo> {
        self.repos.iter().find(|r| r.slug.as_str() == slug)
    }
    pub fn setup_mount(&self) -> Option<&ProjectSetupMount> {
        self.setup.as_ref()
    }
    pub fn access(&self) -> WorkspaceAccess {
        self.access
    }
    pub fn primary_cwd(&self) -> &Path {
        &self.cwd
    }
    pub fn cwd_for_slug(&self, slug: &str) -> Option<PathBuf> {
        self.repo_by_slug(slug).map(|r| r.guest_path.clone())
    }
    pub fn additional_dirs(&self) -> Vec<(PathBuf, WorkspaceAccess)> {
        self.repos
            .iter()
            .filter(|r| r.guest_path != self.cwd)
            .map(|r| (r.guest_path.clone(), r.access))
            .chain(self.setup.iter().map(|s| (s.guest_path.clone(), s.access)))
            .collect()
    }
    pub fn guest_path_for(&self, host: &Path) -> Option<PathBuf> {
        self.repos
            .iter()
            .map(|r| (&r.host_path, &r.guest_path))
            .chain(self.setup.iter().map(|s| (&s.host_path, &s.guest_path)))
            .filter_map(|(root, guest)| {
                host.strip_prefix(root).ok().map(|rel| {
                    (
                        root.components().count(),
                        super::paths::guest_path_join(guest, rel),
                    )
                })
            })
            .max_by_key(|(len, _)| *len)
            .map(|(_, p)| p)
    }
    pub fn context_project_id(&self) -> ProjectId {
        self.pin.project_id
    }
    pub fn binding_set_digest(&self) -> &str {
        &self.digest
    }
    pub fn checkouts(&self) -> &[RepoCheckout] {
        &self.checkouts
    }

    /// Caller verifies Git ownership before supplying substituted checkouts.
    pub fn rerooted(&self, checkouts: &[RepoCheckout]) -> Result<Self, ProjectWorkspaceError> {
        self.verify_sources()?;
        let mut next = self.clone();
        let mut seen = std::collections::HashSet::new();
        for c in checkouts {
            if !seen.insert(c.binding) {
                return Err(invalid("duplicate worktree binding"));
            }
            let r = next
                .repos
                .iter_mut()
                .find(|r| r.binding == c.binding)
                .ok_or(ProjectWorkspaceError::UnknownBinding(c.binding))?;
            if c.original_root != r.original_root || !r.is_git {
                return Err(invalid("worktree source mismatch"));
            }
            normal_host_absolute(&c.run_checkout)?;
            r.authority = self
                .pin
                .binding(c.binding)
                .ok_or(ProjectWorkspaceError::UnknownBinding(c.binding))?
                .authority
                .verified_worktree(&c.run_checkout);
            r.host_path = c.run_checkout.clone();
            r.git_dirs = r.authority.git_dirs().to_vec();
            if !r.git_dirs.contains(&c.git_common_dir) {
                return Err(invalid("unapproved Git common directory"));
            }
            r.git = derive_git(r)?;
        }
        next.checkouts = checkouts.to_vec();
        // Creation belongs to an allocation attempt, not the stable checkout
        // identity used to resume the run. Guards retain the original receipts.
        for checkout in &mut next.checkouts {
            checkout.created_by_run = false;
        }
        next.validate_layout(&[])?;
        next.capture_sources()?;
        for (path, identity) in &self.sources {
            if next
                .sources
                .iter()
                .find(|(p, _)| p == path)
                .is_some_and(|(_, id)| id != identity)
            {
                return Err(invalid("source changed while substituting worktrees"));
            }
        }
        // Exact checkout identity participates in container/sandbox reuse.
        next.digest = crate::data::fs::hash::sha256_hex(
            serde_json::to_vec(&(
                next.pin.binding_set_digest(),
                next.repos
                    .iter()
                    .map(|r| (&r.binding, &r.host_path))
                    .collect::<Vec<_>>(),
            ))
            .map_err(invalid)?,
        );
        Ok(next)
    }
    /// The same plan with every repository (and its Git directories) mounted
    /// read-only while the project setup mount keeps its access. Used by the
    /// Dockerfile-refresh audit, which reads every repository but may write
    /// only `/awman/project` (security review M12).
    /// Every host directory this plan mounts or substitutes: each binding's
    /// original root and run checkout, its Git directories and the setup
    /// folder. The host-agent ping must never resolve an executable inside
    /// any of them (security review M2).
    pub fn host_roots(&self) -> Vec<PathBuf> {
        let mut roots = Vec::new();
        for repo in self.repos.iter().chain(&self.omitted) {
            roots.push(repo.host_path.clone());
            roots.push(repo.original_root.clone());
            roots.extend(repo.git_dirs.iter().cloned());
        }
        if let Some(setup) = &self.setup {
            roots.push(setup.host_path.clone());
        }
        roots.sort();
        roots.dedup();
        roots
    }
    /// Record or check the identity of an image this invocation launches (F02).
    pub fn pin_image(&self, image: &str, id: &str) -> Result<(), ProjectWorkspaceError> {
        self.image_pins.check(image, id)
    }
    pub fn with_read_only_repos(&self) -> Self {
        let mut next = self.clone();
        for r in &mut next.repos {
            set_repo_access(r, WorkspaceAccess::ReadOnly);
        }
        next
    }

    /// An audit writes only the selected setup source. With primary setup
    /// that repository must remain writable; every other repository is read-only.
    pub fn for_setup_audit(&self) -> Self {
        let mut next = self.with_read_only_repos();
        if next.setup_source() == SetupSource::PrimaryRepo {
            for repo in &mut next.repos {
                if repo.binding == next.pin.primary {
                    // Restore the primary exactly as this plan has it (its
                    // Git view included); a repository whose access already
                    // differs from the plan's stays read-only.
                    if let Some(original) = self
                        .repos
                        .iter()
                        .find(|r| r.binding == repo.binding && r.access == self.access)
                    {
                        *repo = original.clone();
                    }
                }
            }
        }
        next
    }
    pub fn restricted_to(&self, access: WorkspaceAccess) -> Self {
        let mut next = self.clone();
        if access == WorkspaceAccess::ReadOnly {
            next.access = access;
            for r in &mut next.repos {
                set_repo_access(r, access);
            }
            if let Some(s) = &mut next.setup {
                s.access = access;
            }
        }
        next
    }
    pub fn to_persisted(&self) -> String {
        // Only the full invocation plan is persisted; a step view is derived.
        debug_assert!(
            self.omitted.is_empty(),
            "a narrowed step view is not persisted"
        );
        serde_json::to_string(&PersistedWorkspace {
            version: 1,
            pin: self.pin.to_persisted(),
            access: self.access,
            base: self.setup.as_ref().map(|s| {
                s.base_dockerfile_guest_path
                    .strip_prefix("/awman/project")
                    .expect("validated setup path")
                    .to_path_buf()
            }),
            checkouts: self.checkouts.clone(),
            sources: self.sources.clone(),
            git_protection: Some(self.git_protection_identity()),
            agent: self
                .setup
                .as_ref()
                .and_then(|s| s.agent_dockerfile_guest_path.as_ref())
                .and_then(|p| p.file_name())
                .and_then(|p| p.to_str())
                .and_then(|p| p.strip_prefix("Dockerfile."))
                .map(str::to_string),
        })
        .expect("workspace serializes")
    }
    pub fn from_persisted(text: &str) -> Result<Self, ProjectWorkspaceError> {
        let p: PersistedWorkspace = serde_json::from_str(text).map_err(invalid)?;
        if p.version != 1 {
            return Err(invalid("unsupported workspace version"));
        }
        let pin = ProjectPin::from_persisted(&p.pin).map_err(invalid)?;
        let mut plan = Self::build(ProjectWorkspaceInput {
            pin: &pin,
            access: p.access,
            project_dockerfile_override: p.base.as_deref(),
            agent: p.agent.as_deref(),
            other_guest_paths: &[],
        })?;
        if p.checkouts
            .iter()
            .any(|c| c.run_checkout != c.original_root && c.branch.is_empty())
        {
            return Err(invalid("saved checkout has no recorded branch; use --branch or --worktree to open work from earlier versions"));
        }
        if !p.checkouts.is_empty() {
            plan = plan.rerooted(&p.checkouts)?;
        }
        // A record without the current Git protection (or with another) is
        // never resumed: stop and recreate, nothing is migrated (WI 0148).
        if p.git_protection.as_deref() != Some(plan.git_protection_identity().as_str()) {
            return Err(ProjectWorkspaceError::GitProtectionChanged {
                checkout: plan.primary().host_path.clone(),
            });
        }
        // Never refresh identities while decoding a private snapshot.
        if plan.sources != p.sources {
            return Err(invalid("persisted mount identity changed"));
        }
        plan.sources = p.sources;
        plan.verify_sources()?;
        Ok(plan)
    }
}

fn invalid(e: impl std::fmt::Display) -> ProjectWorkspaceError {
    ProjectWorkspaceError::Persisted(e.to_string())
}

use crate::data::config::overlays::OverlayPermission;

/// One mount of the layout check, tagged with the repository that owns it.
struct LayoutMount<'a> {
    host: &'a Path,
    guest: &'a Path,
    permission: OverlayPermission,
    owner: Option<usize>,
}
impl LayoutMount<'_> {
    fn as_ref(&self) -> crate::data::git_layout::MountRef<'_> {
        crate::data::git_layout::MountRef {
            host: self.host,
            guest: self.guest,
            permission: self.permission,
        }
    }
}

fn permission_of(access: WorkspaceAccess) -> OverlayPermission {
    if access.is_read_only() {
        OverlayPermission::ReadOnly
    } else {
        OverlayPermission::ReadWrite
    }
}

fn git_layout_error(e: crate::data::git_layout::GitLayoutError) -> ProjectWorkspaceError {
    match e {
        crate::data::git_layout::GitLayoutError::Unsupported { path, reason } => {
            ProjectWorkspaceError::UnsupportedGitLayout { path, reason }
        }
    }
}

/// The protected Git view of `repo`'s checkout, from the checkout and the
/// Git directories its authority already allows (a linked worktree's common
/// directory was verified with Git when the authority was re-rooted). A
/// writable main checkout gets its empty registry directory created first.
fn derive_git(
    repo: &MountedRepo,
) -> Result<Option<crate::data::git_layout::ProtectedGitMounts>, ProjectWorkspaceError> {
    use crate::data::git_layout::{
        ensure_registry_dir, CheckoutKind, PresentOptionalPaths, ProtectedGitLayout,
    };
    let Some(layout) =
        ProtectedGitLayout::inspect(&repo.host_path, &repo.git_dirs).map_err(git_layout_error)?
    else {
        return Ok(None);
    };
    if layout.kind() == CheckoutKind::Main && !repo.access.is_read_only() {
        ensure_registry_dir(&layout).map_err(git_layout_error)?;
    }
    let present = PresentOptionalPaths::observe(&layout);
    layout
        .plan(&repo.guest_path, repo.access, &present)
        .map(Some)
        .map_err(git_layout_error)
}

/// Set `repo`'s access and re-plan its Git view for it. Narrowing to
/// read-only only removes writable children, so it cannot fail.
fn set_repo_access(repo: &mut MountedRepo, access: WorkspaceAccess) {
    repo.access = access;
    repo.git = repo.git.as_ref().map(|g| {
        g.with_access(access)
            .expect("narrowing a validated Git plan to read-only cannot fail")
    });
}
fn overlaps(a: &Path, b: &Path) -> bool {
    a.starts_with(b) || b.starts_with(a)
}
fn normal_relative(p: &Path) -> Result<(), ProjectWorkspaceError> {
    if p.as_os_str().is_empty()
        || p.components()
            .any(|c| !matches!(c, std::path::Component::Normal(_)))
    {
        return Err(invalid("path must have normal relative components"));
    }
    crate::data::project::prompt_data::prompt_literal(
        p.to_str().ok_or_else(|| invalid("non UTF-8 path"))?,
    )
    .map_err(invalid)?;
    Ok(())
}
fn normal_host_absolute(p: &Path) -> Result<(), ProjectWorkspaceError> {
    #[cfg(windows)]
    {
        use std::path::{Component, Prefix};
        let mut components = p.components();
        if !matches!(
            components.next(),
            Some(Component::Prefix(prefix))
                if matches!(prefix.kind(), Prefix::Disk(_) | Prefix::VerbatimDisk(_))
        ) || !matches!(components.next(), Some(Component::RootDir))
            || components.any(|part| {
                !matches!(part, Component::Normal(name) if !name.to_string_lossy().contains(':'))
            })
        {
            return Err(invalid("host mount path must be a plain absolute local path"));
        }
        if p.to_str().is_none_or(|path| path.contains(',')) {
            return Err(invalid("mount path has unsupported runtime delimiter"));
        }
        crate::data::project::prompt_data::prompt_literal(
            p.to_str().ok_or_else(|| invalid("non UTF-8 path"))?,
        )
        .map_err(invalid)?;
        return Ok(());
    }
    #[cfg(not(windows))]
    normal_guest_absolute(p)
}

fn normal_guest_absolute(p: &Path) -> Result<(), ProjectWorkspaceError> {
    if p.to_str().is_none_or(|p| p.contains([':', '\\', ','])) {
        return Err(invalid("mount path has unsupported runtime delimiter"));
    }
    if !p
        .to_str()
        .is_some_and(|path| path.starts_with('/') && !path.contains("//"))
        || p.components().any(|c| {
            matches!(
                c,
                std::path::Component::ParentDir | std::path::Component::CurDir
            )
        })
    {
        return Err(invalid("path must be absolute and normalized"));
    }
    crate::data::project::prompt_data::prompt_literal(
        p.to_str().ok_or_else(|| invalid("non UTF-8 path"))?,
    )
    .map_err(invalid)?;
    Ok(())
}
fn agent_dockerfile(agent: &str) -> Result<PathBuf, ProjectWorkspaceError> {
    crate::data::session::AgentName::new(agent).map_err(invalid)?;
    normal_relative(Path::new(agent))?;
    Ok(Path::new(".awman").join(format!("Dockerfile.{agent}")))
}
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct PersistedWorkspace {
    version: u32,
    pin: String,
    access: WorkspaceAccess,
    base: Option<PathBuf>,
    agent: Option<String>,
    checkouts: Vec<RepoCheckout>,
    sources: Vec<(
        PathBuf,
        Option<crate::data::mount_authority::SourceIdentity>,
    )>,
    /// [`ResolvedProjectWorkspace::git_protection_identity`] when saved.
    /// Absent in records written before WI 0148, which are refused.
    #[serde(default)]
    git_protection: Option<String>,
}

/// One container's actual cwd/access/agent, derived from an immutable invocation plan.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProjectLaunchView {
    plan: std::sync::Arc<ResolvedProjectWorkspace>,
    agent: String,
    cwd: PathBuf,
    agent_dockerfile: Option<PathBuf>,
    /// Exclusion plans for this view's selected mounts only (WI 0177).
    /// Empty unless set through [`Self::with_workspace_exclusions`].
    workspace_exclusions: Vec<crate::data::workspace::WorkspaceExclusionPlan>,
}
impl ProjectLaunchView {
    pub fn new(
        plan: std::sync::Arc<ResolvedProjectWorkspace>,
        agent: &str,
        cwd: &Path,
        access: WorkspaceAccess,
    ) -> Result<Self, ProjectWorkspaceError> {
        normal_guest_absolute(cwd)?;
        agent_dockerfile(agent)?;
        if !plan.repos.iter().any(|r| cwd.starts_with(&r.guest_path)) {
            return Err(ProjectWorkspaceError::SubdirOutsideBinding {
                subdir: cwd.display().to_string(),
            });
        }
        let agent_dockerfile = plan.setup.as_ref().map(|s| {
            super::paths::guest_path_join(
                &s.guest_path,
                &agent_dockerfile(agent).expect("validated agent"),
            )
        });
        let view = Self {
            plan: std::sync::Arc::new(plan.restricted_to(access)),
            agent: agent.into(),
            cwd: cwd.to_path_buf(),
            agent_dockerfile,
            workspace_exclusions: Vec::new(),
        };
        Ok(view)
    }
    pub fn plan(&self) -> &ResolvedProjectWorkspace {
        &self.plan
    }
    /// The mounts this view renders, for exclusion resolution.
    pub fn exclusion_mounts(&self) -> Vec<crate::data::workspace::WorkspaceExclusionMount> {
        self.plan.exclusion_mounts()
    }
    /// Attach resolved exclusion plans. Each plan must belong to a
    /// repository this view mounts, with that repository's exact host root,
    /// guest root and effective access, and at most one plan per binding.
    /// The invocation plan is never changed.
    pub fn with_workspace_exclusions(
        mut self,
        plans: Vec<crate::data::workspace::WorkspaceExclusionPlan>,
    ) -> Result<Self, ProjectWorkspaceError> {
        let mismatch =
            |reason: String| ProjectWorkspaceError::WorkspaceExclusionMismatch { reason };
        for (i, plan) in plans.iter().enumerate() {
            let Some(binding) = plan.binding() else {
                return Err(mismatch(
                    "a Default-session exclusion plan cannot attach to a project view".into(),
                ));
            };
            if plans[..i].iter().any(|p| p.binding() == Some(binding)) {
                return Err(mismatch(format!(
                    "binding {binding} has more than one plan"
                )));
            }
            let repo = self
                .plan
                .repos
                .iter()
                .find(|r| r.binding == binding)
                .ok_or_else(|| {
                    mismatch(format!("binding {binding} is not mounted by this view"))
                })?;
            if plan.host_root() != repo.host_path
                || plan.guest_root() != repo.guest_path
                || plan.access() != repo.access
            {
                return Err(mismatch(format!(
                    "plan for {} does not match the mounted root, destination or access",
                    repo.slug
                )));
            }
            if plan.targets().is_empty() {
                return Err(mismatch(format!("plan for {} has no targets", repo.slug)));
            }
        }
        self.workspace_exclusions = plans;
        Ok(self)
    }
    /// The exclusion plans of this view's selected mounts (may be empty).
    pub fn workspace_exclusions(&self) -> &[crate::data::workspace::WorkspaceExclusionPlan] {
        &self.workspace_exclusions
    }
    pub fn cwd(&self) -> &Path {
        &self.cwd
    }
    pub fn agent(&self) -> &str {
        &self.agent
    }
    pub fn additional_dirs(&self) -> Vec<(PathBuf, WorkspaceAccess)> {
        self.plan
            .repos
            .iter()
            .filter(|r| r.guest_path != self.cwd)
            .map(|r| (r.guest_path.clone(), r.access))
            .chain(
                self.plan
                    .setup
                    .iter()
                    .map(|s| (s.guest_path.clone(), s.access)),
            )
            .collect()
    }
    /// The guest path of the effective agent recipe,
    /// `<setup guest>/.awman/Dockerfile.<agent>`, for every image source
    /// (generated, rendered from an approved companion Dockerfile, or
    /// hand-maintained). A custom definition's companion is an approved
    /// source, not the recipe, and is never described here. `None` without
    /// a project-owned setup mount.
    pub fn agent_dockerfile_guest_path(&self) -> Option<PathBuf> {
        self.agent_dockerfile.clone()
    }
    pub fn verify_sources(&self) -> Result<(), ProjectWorkspaceError> {
        self.plan.verify_sources()?;
        for plan in &self.workspace_exclusions {
            plan.verify_sources().map_err(invalid)?;
        }
        let repo = self
            .plan
            .repos
            .iter()
            .find(|r| self.cwd.starts_with(&r.guest_path))
            .expect("validated cwd");
        let host = repo.host_path.join(
            self.cwd
                .strip_prefix(&repo.guest_path)
                .expect("validated cwd"),
        );
        let actual = std::fs::canonicalize(host).map_err(invalid)?;
        if !actual.starts_with(&repo.host_path) || !actual.is_dir() {
            return Err(invalid("cwd escapes repository"));
        }
        Ok(())
    }
}

/// Stable, guest-only namespaces shared with context-overlay resolution.
pub const PROJECT_SETUP_GUEST_PATH: &str = "/awman/project";
pub const PROJECT_CONTEXT_GUEST_PATH: &str = "/awman/context/project";
pub fn secondary_repo_context_guest_path(slug: &RepoSlug) -> PathBuf {
    super::paths::secondary_repo_context_guest_path(slug)
}

pub const SECONDARY_REPO_CONTEXT_GUEST_ROOT: &str = "/awman/context/repos";

fn directory_access(path: &Path, access: WorkspaceAccess) -> Result<(), ProjectWorkspaceError> {
    let metadata = std::fs::metadata(path).map_err(invalid)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = metadata.permissions().mode();
        if mode & 0o444 == 0 || mode & 0o111 == 0 {
            return Err(invalid(
                "required project directory has no read/traversal permission",
            ));
        }
    }
    if !access.is_read_only() && metadata.permissions().readonly() {
        return Err(invalid(
            "required writable project directory is not writable",
        ));
    }
    std::fs::read_dir(path).map_err(invalid)?;
    Ok(())
}

/// A pinned two-directory project plan for unit tests: `api` (primary) and
/// `web` under `work`, with project-owned setup at `setup_root` when given,
/// otherwise primary-repository setup.
#[cfg(test)]
pub(crate) fn test_plan(
    work: &Path,
    setup_root: Option<&Path>,
    agent: Option<&str>,
) -> std::sync::Arc<ResolvedProjectWorkspace> {
    let bindings: Vec<_> = ["api", "web"]
        .into_iter()
        .map(|slug| {
            let root = work.join(slug);
            std::fs::create_dir_all(&root).unwrap();
            let root = root.canonicalize().unwrap();
            PinnedBinding {
                id: RepoBindingId::new(),
                slug: RepoSlug::parse(slug).unwrap(),
                mount_scope: BindingMountScope::Directory,
                authority: MountAuthority::exact_workdir(&root).unwrap(),
                host_root: root,
                is_git: false,
            }
        })
        .collect();
    let id = ProjectId::new();
    let name = ProjectName::parse("Payments").unwrap();
    let dir = ProjectDirName::derive(&name, id, &[]);
    let (setup_source, setup_root) = match setup_root {
        Some(root) => {
            std::fs::create_dir_all(root).unwrap();
            (
                SetupSource::Project,
                SetupRoot::Project {
                    root: root.canonicalize().unwrap(),
                    project_id: id,
                    dir_name: dir.clone(),
                },
            )
        }
        None => (
            SetupSource::PrimaryRepo,
            SetupRoot::Repo {
                root: bindings[0].host_root.clone(),
            },
        ),
    };
    let pin = ProjectPin {
        project_id: id,
        name,
        dir_name: dir,
        config_revision: ProjectRevision::of_bytes(b"{}"),
        metadata_digest: "test".into(),
        setup_source,
        setup_root,
        primary: bindings[0].id,
        bindings,
        subdir: None,
    };
    std::sync::Arc::new(
        ResolvedProjectWorkspace::build(ProjectWorkspaceInput {
            pin: &pin,
            access: WorkspaceAccess::ReadWrite,
            project_dockerfile_override: None,
            agent,
            other_guest_paths: &[],
        })
        .unwrap(),
    )
}
