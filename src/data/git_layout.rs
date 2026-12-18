//! The protected Git view of one authorized checkout (WI 0148).
//!
//! A container that mounts a Git checkout must not be able to delete,
//! rewrite or replace the linkage that connects it to the main checkout and
//! to sibling worktrees. The boundary is the mount layout: this module
//! describes the authorized checkout ([`ProtectedGitLayout`]) and derives the
//! ordered, versioned list of mounts that expose its Git metadata
//! ([`ProtectedGitMounts`]). See `aspec/architecture/security.md`,
//! "Worktree Git metadata protection".
//!
//! Layer 0: path and file inspection only, never Git. A linked checkout's
//! common directory must already be authorized by the caller (Layer 1
//! verified it with Git, see `GitEngine::protected_layout`, or a
//! [`MountAuthority`](crate::data::mount_authority::MountAuthority) recorded
//! that verification). The checkout's pointer file only selects which
//! registration inside that authorized directory is the checkout's own, and
//! only after the registration's back-pointer and `commondir` agree; its
//! contents never authorize a mount source outside the authorized
//! directories.
//!
//! The single host write here is [`ensure_registry_dir`]: creating an absent,
//! empty `worktrees` directory for a writable main-checkout launch. Nothing
//! here changes permissions, locks worktrees, rewrites pointers or repairs
//! metadata.

use std::path::{Path, PathBuf};

use crate::data::config::overlays::OverlayPermission;
use crate::data::mount_authority::SourceIdentity;
use crate::data::workspace::WorkspaceAccess;

/// Version of the plan shape. Part of every plan identity, so a container or
/// record built with another version is never reused.
pub const PROTECTED_GIT_PLAN_VERSION: u32 = 2;

/// Container label carrying [`git_protection_identity`].
pub const GIT_PROTECTION_LABEL: &str = "awman.git-protection";

/// Which kind of checkout a layout describes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum CheckoutKind {
    /// `.git` is the common Git directory, inside the checkout.
    Main,
    /// `.git` is a pointer file to `<common>/worktrees/<name>`.
    Linked,
}

/// The repository's ref storage format, as far as the view is concerned.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum RefStorage {
    Files,
    Reftable,
}

/// Why a checkout has no supported protected view.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum GitLayoutError {
    #[error("unsupported Git layout at {path}: {reason}")]
    Unsupported { path: PathBuf, reason: String },
}

fn unsupported(path: &Path, reason: impl Into<String>) -> GitLayoutError {
    GitLayoutError::Unsupported {
        path: path.to_path_buf(),
        reason: reason.into(),
    }
}

/// The immutable description of one authorized checkout. Every path is
/// canonical on the host. Built only by [`ProtectedGitLayout::inspect`].
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct ProtectedGitLayout {
    kind: CheckoutKind,
    checkout_root: PathBuf,
    common_dir: PathBuf,
    own_admin: PathBuf,
    registry: PathBuf,
    ref_storage: RefStorage,
}

/// The role a host path plays in a layout. Classification is by role in the
/// supported layout, never by a filename prefix.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GitPathClass {
    /// The selected checkout's own `HEAD`, index, per-worktree refs/logs and
    /// operation state, present or absent.
    OwnOperational,
    /// Shared objects, shared refs and their reflogs, `packed-refs`,
    /// `reftable`, `shallow`, `lfs`.
    SharedStore,
    /// Directory entries and files that link the checkout to its repository:
    /// the checkout's `.git`, the common directory entry, the own
    /// administrative directory entry and its `gitdir` / `commondir`.
    StructuralLinkage,
    /// The `worktrees` registry directory entry.
    Registry,
    /// Any registration other than the selected checkout's own, including
    /// ones that do not exist yet.
    ForeignAdmin,
    /// The main checkout's administration while a linked checkout is
    /// selected (`HEAD`, index, `logs/HEAD`, operation state and the main
    /// checkout's per-worktree ref namespaces).
    MainAdmin,
    /// Repository configuration, hooks, `info/` and other common-root entries.
    CommonConfig,
    /// Not Git metadata of this layout (source files, other paths).
    Outside,
}

/// The typed role of one plan mount.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum GitMountRole {
    /// Main: `R/.git` read-write, pins the `.git` entry.
    DotGitPin,
    /// Main: `R/.git/worktrees` read-only, the live registry.
    Registry,
    /// Linked: the checkout's `.git` pointer file, read-only.
    CheckoutPointer,
    /// The same pointer at its verified host path so Git sees a live checkout
    /// when it follows the registration's backlink during worktree pruning.
    BacklinkTarget,
    /// Linked: the common directory, read-only, at its host path.
    CommonView,
    SharedObjects,
    SharedRefs,
    SharedRefLogs,
    SharedReftable,
    SharedLfs,
    /// Linked: the main checkout's `refs/bisect|worktree|rewritten`, read-only.
    MainPerWorktreeRefs,
    /// Linked: the own administrative directory, read-write.
    OwnAdmin,
    /// Linked: `A/gitdir`, read-only file.
    OwnGitdirLink,
    /// Linked: `A/commondir`, read-only file.
    OwnCommondirLink,
}

/// Whether a plan mount binds a directory or a single file.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum GitMountKind {
    Directory,
    File,
}

/// One mount of a plan.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProtectedGitMount {
    host: PathBuf,
    guest: PathBuf,
    permission: OverlayPermission,
    role: GitMountRole,
    kind: GitMountKind,
}

impl ProtectedGitMount {
    pub fn host(&self) -> &Path {
        &self.host
    }
    pub fn guest(&self) -> &Path {
        &self.guest
    }
    pub fn permission(&self) -> OverlayPermission {
        self.permission
    }
    pub fn role(&self) -> GitMountRole {
        self.role
    }
    pub fn kind(&self) -> GitMountKind {
        self.kind
    }
    fn as_ref(&self) -> MountRef<'_> {
        MountRef {
            host: &self.host,
            guest: &self.guest,
            permission: self.permission,
        }
    }
}

/// A mount as the final union sees it: host source, guest destination and
/// access. Lets this layer compare mounts without naming Layer 1 types.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MountRef<'a> {
    pub host: &'a Path,
    pub guest: &'a Path,
    pub permission: OverlayPermission,
}

/// Which optional sources of a layout exist at plan time. Observed on the
/// host by [`PresentOptionalPaths::observe`]; a missing optional source is
/// simply not mounted.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PresentOptionalPaths {
    pub registry: bool,
    pub logs_refs: bool,
    pub reftable: bool,
    pub lfs: bool,
    pub main_bisect_refs: bool,
    pub main_worktree_refs: bool,
    pub main_rewritten_refs: bool,
    /// On-disk identity of the registry directory (main checkout only).
    pub registry_identity: Option<SourceIdentity>,
}

/// The validated plan for one repository in one container.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProtectedGitMounts {
    version: u32,
    layout: ProtectedGitLayout,
    workspace_guest: PathBuf,
    access: WorkspaceAccess,
    present: PresentOptionalPaths,
    mounts: Vec<ProtectedGitMount>,
}

/// Root entries of a common directory that belong to the main checkout's own
/// administration (its per-worktree state). Every other root entry is common
/// configuration or a shared store.
const MAIN_OPERATIONAL_ENTRIES: &[&str] = &[
    "HEAD",
    "index",
    "index.lock",
    "ORIG_HEAD",
    "FETCH_HEAD",
    "MERGE_HEAD",
    "MERGE_MSG",
    "MERGE_MODE",
    "MERGE_RR",
    "MERGE_AUTOSTASH",
    "AUTO_MERGE",
    "CHERRY_PICK_HEAD",
    "REVERT_HEAD",
    "BISECT_LOG",
    "BISECT_START",
    "BISECT_EXPECTED_REV",
    "BISECT_ANCESTORS_OK",
    "BISECT_NAMES",
    "BISECT_TERMS",
    "BISECT_RUN",
    "BISECT_HEAD",
    "COMMIT_EDITMSG",
    "SQUASH_MSG",
    "TAG_EDITMSG",
    "NOTES_MERGE_PARTIAL",
    "NOTES_MERGE_REF",
    "NOTES_MERGE_WORKTREE",
    "rebase-merge",
    "rebase-apply",
    "sequencer",
    "config.worktree",
    "rr-cache",
];

/// Shared stores at the common root.
const SHARED_ROOT_ENTRIES: &[&str] = &[
    "objects",
    "refs",
    "packed-refs",
    "packed-refs.lock",
    "reftable",
    "shallow",
    "shallow.lock",
    "lfs",
];

/// Per-worktree ref namespaces that Git stores under `refs/` of the
/// worktree's own Git directory (for the main checkout: the common `refs/`).
const PER_WORKTREE_REF_DIRS: &[&str] = &["bisect", "worktree", "rewritten"];

fn canonical(path: &Path) -> Option<PathBuf> {
    std::fs::canonicalize(path).ok()
}

/// `path` exists, is a directory and is not itself a symlink/reparse point.
fn real_dir(path: &Path) -> bool {
    std::fs::symlink_metadata(path).is_ok_and(|m| m.is_dir() && !m.file_type().is_symlink())
}

/// `path` exists, is a regular file and is not itself a symlink.
fn real_file(path: &Path) -> bool {
    std::fs::symlink_metadata(path).is_ok_and(|m| m.is_file())
}

/// Case-insensitive host filesystems compare names after folding.
fn fold(path: &Path) -> PathBuf {
    if cfg!(any(target_os = "macos", windows)) {
        PathBuf::from(path.to_string_lossy().to_lowercase())
    } else {
        path.to_path_buf()
    }
}

/// `a` equals or lies inside `b`, compared after case folding where the host
/// filesystem is case-insensitive.
fn within(a: &Path, b: &Path) -> bool {
    fold(a).starts_with(fold(b))
}

fn overlaps(a: &Path, b: &Path) -> bool {
    within(a, b) || within(b, a)
}

/// Compare canonical host paths using the layout.s host case rules.
pub fn host_paths_overlap(a: &Path, b: &Path) -> bool {
    overlaps(a, b)
}

fn path_from_bytes(bytes: &[u8]) -> PathBuf {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        PathBuf::from(std::ffi::OsStr::from_bytes(bytes))
    }
    #[cfg(not(unix))]
    {
        PathBuf::from(String::from_utf8_lossy(bytes).into_owned())
    }
}

impl ProtectedGitLayout {
    /// Inspect `checkout_root` and describe its authorized Git layout.
    ///
    /// - `Ok(None)`: the checkout has no Git view (not a Git checkout, or a
    ///   `.git` pointer that is not a verified linked worktree of one of
    ///   `authorized_common_dirs`, such as `--separate-git-dir` or a
    ///   submodule checkout). No Git mount is made, as before.
    /// - `Ok(Some(_))`: a supported main or linked checkout.
    /// - `Err(_)`: a layout that would expose protected metadata under a
    ///   second name or that does not verify; the launch must refuse.
    ///
    /// `authorized_common_dirs` are the common directories the caller's
    /// mount authority already allows (for a linked checkout, the directory
    /// `validate_worktree_owner` returned). A main checkout's `.git` lies
    /// inside the authorized root and needs no entry.
    pub fn inspect(
        checkout_root: &Path,
        authorized_common_dirs: &[PathBuf],
    ) -> Result<Option<Self>, GitLayoutError> {
        let root = canonical(checkout_root)
            .ok_or_else(|| unsupported(checkout_root, "the checkout cannot be resolved"))?;
        if !real_dir(&root) {
            return Err(unsupported(&root, "the checkout is not a directory"));
        }
        if root
            .ancestors()
            .any(crate::data::mount_authority::is_git_dir)
        {
            return Err(unsupported(
                &root,
                "the workspace is inside Git administrative metadata, not a checkout",
            ));
        }
        let dot_git = root.join(".git");
        let meta = match std::fs::symlink_metadata(&dot_git) {
            Ok(meta) => meta,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => {
                return Err(unsupported(
                    &dot_git,
                    format!("cannot inspect checkout metadata ({e})"),
                ))
            }
        };
        if meta.file_type().is_symlink() {
            return Err(unsupported(
                &dot_git,
                "`.git` is a symlink; the common Git directory would have a second, writable name in the workspace",
            ));
        }
        if meta.is_dir() {
            return Self::inspect_main(root, authorized_common_dirs).map(Some);
        }
        if !meta.is_file() {
            return Err(unsupported(
                &dot_git,
                "`.git` is neither a directory nor a file",
            ));
        }
        let authorized: Vec<PathBuf> = authorized_common_dirs
            .iter()
            .filter_map(|dir| canonical(dir))
            .collect();
        if authorized.is_empty() {
            // Omitting an auxiliary view cannot protect metadata already inside
            // the workspace under another name. Only use the pointer to refuse.
            if meta.len() > 4096 {
                return Err(unsupported(
                    &dot_git,
                    "Git pointer exceeds the supported path length",
                ));
            }
            let pointer =
                std::fs::read(&dot_git).map_err(|e| unsupported(&dot_git, e.to_string()))?;
            if let Some(target) = pointer.trim_ascii_end().strip_prefix(b"gitdir: ") {
                if canonical(&root.join(path_from_bytes(target)))
                    .is_some_and(|dir| within(&dir, &root))
                {
                    return Err(unsupported(
                        &dot_git,
                        "Git administration is inside the mounted workspace",
                    ));
                }
            }
            // A pointer this launch is not authorized to follow: no Git view,
            // exactly as before (the pointer dangles in the guest).
            return Ok(None);
        }
        Self::inspect_linked(root, &authorized).map(Some)
    }

    fn inspect_main(root: PathBuf, authorized: &[PathBuf]) -> Result<Self, GitLayoutError> {
        let common = root.join(".git");
        if canonical(&common).as_deref() != Some(common.as_path()) {
            return Err(unsupported(&common, "`.git` does not resolve to itself"));
        }
        if !real_dir(&common.join("objects")) || !common.join("HEAD").exists() {
            return Err(unsupported(
                &common,
                "`.git` is not a Git directory (missing HEAD or objects)",
            ));
        }
        if common.join("commondir").exists() || common.join("gitdir").exists() {
            return Err(unsupported(
                &common,
                "`.git` is a linked worktree's administrative directory, not a main checkout's",
            ));
        }
        // A main checkout whose launch also authorizes a common directory
        // elsewhere would mount a second repository's metadata.
        for dir in authorized {
            if canonical(dir).as_deref() != Some(common.as_path()) && !within(dir, &root) {
                return Err(unsupported(
                    dir,
                    "a main checkout's launch authorizes a different common Git directory",
                ));
            }
        }
        let registry = common.join("worktrees");
        if std::fs::symlink_metadata(&registry).is_ok() && !real_dir(&registry) {
            return Err(unsupported(
                &registry,
                "the worktree registry is not a real directory",
            ));
        }
        let ref_storage = ref_storage(&common);
        Ok(Self {
            kind: CheckoutKind::Main,
            own_admin: common.clone(),
            registry,
            checkout_root: root,
            common_dir: common,
            ref_storage,
        })
    }

    fn inspect_linked(root: PathBuf, authorized: &[PathBuf]) -> Result<Self, GitLayoutError> {
        let dot_git = root.join(".git");
        let bad = |reason: &str| unsupported(&dot_git, reason.to_string());
        let pointer = std::fs::read(&dot_git).map_err(|_| bad("cannot read the `.git` pointer"))?;
        let pointer = pointer.strip_suffix(b"\n").unwrap_or(&pointer);
        let pointer = pointer.strip_suffix(b"\r").unwrap_or(pointer);
        let pointer = pointer
            .strip_prefix(b"gitdir: ")
            .ok_or_else(|| bad("the `.git` file is not a gitdir pointer"))?;
        let named = root.join(path_from_bytes(pointer));
        let admin =
            canonical(&named).ok_or_else(|| bad("the `.git` pointer names a missing directory"))?;
        if !real_dir(&admin) {
            return Err(bad("the administrative directory is not a real directory"));
        }
        let registry = admin
            .parent()
            .map(Path::to_path_buf)
            .ok_or_else(|| bad("the administrative directory has no parent"))?;
        if registry.file_name().is_none_or(|n| n != "worktrees") || !real_dir(&registry) {
            return Err(bad(
                "the administrative directory is not directly inside a `worktrees` registry",
            ));
        }
        let common = registry
            .parent()
            .map(Path::to_path_buf)
            .ok_or_else(|| bad("the registry has no parent"))?;
        if !real_dir(&common) || canonical(&common).as_deref() != Some(common.as_path()) {
            return Err(bad("the common Git directory is not a real directory"));
        }
        if !authorized.iter().any(|dir| dir == &common) {
            return Err(bad(
                "the worktree's common Git directory is not authorized for this launch",
            ));
        }
        if within(&common, &root) || within(&root, &common) {
            return Err(bad(
                "the common Git directory overlaps the checkout; it would be writable under another name",
            ));
        }
        for (name, kind) in [("gitdir", "back-pointer"), ("commondir", "commondir link")] {
            if !real_file(&admin.join(name)) {
                return Err(bad(&format!(
                    "the registration's {kind} is not a regular file"
                )));
            }
        }
        let backlink = std::fs::read(admin.join("gitdir"))
            .map_err(|_| bad("cannot read the registration's back-pointer"))?;
        let backlink = path_from_bytes(backlink.strip_suffix(b"\n").unwrap_or(&backlink));
        if canonical(&backlink) != canonical(&dot_git) {
            return Err(bad(
                "the registration's back-pointer does not name this checkout",
            ));
        }
        let commondir = std::fs::read(admin.join("commondir"))
            .map_err(|_| bad("cannot read the registration's commondir"))?;
        let commondir = path_from_bytes(commondir.trim_ascii());
        if canonical(&admin.join(commondir)).as_deref() != Some(common.as_path()) {
            return Err(bad(
                "the registration's commondir does not name the common Git directory",
            ));
        }
        for required in ["objects", "refs"] {
            if !real_dir(&common.join(required)) {
                return Err(unsupported(
                    &common.join(required),
                    "a required shared store is missing or not a real directory",
                ));
            }
        }
        let ref_storage = ref_storage(&common);
        Ok(Self {
            kind: CheckoutKind::Linked,
            checkout_root: root,
            own_admin: admin,
            registry,
            common_dir: common,
            ref_storage,
        })
    }

    pub fn kind(&self) -> CheckoutKind {
        self.kind
    }
    pub fn checkout_root(&self) -> &Path {
        &self.checkout_root
    }
    pub fn common_dir(&self) -> &Path {
        &self.common_dir
    }
    pub fn own_admin(&self) -> &Path {
        &self.own_admin
    }
    pub fn registry(&self) -> &Path {
        &self.registry
    }
    pub fn ref_storage(&self) -> RefStorage {
        self.ref_storage
    }

    /// The roots of protected metadata: the common directory, the own
    /// administrative directory and the checkout's `.git`. No mount other
    /// than the plan's own (and the owning workspace mount) may equal,
    /// contain or lie inside one of them.
    pub fn protected_roots(&self) -> Vec<PathBuf> {
        let mut roots = vec![self.common_dir.clone()];
        if self.own_admin != self.common_dir {
            roots.push(self.own_admin.clone());
        }
        let dot_git = self.checkout_root.join(".git");
        if !roots.contains(&dot_git) {
            roots.push(dot_git);
        }
        roots
    }

    /// Classify `host_path` (canonical spelling expected) by its role in
    /// this layout. Pure; absent paths classify like present ones.
    pub fn classify(&self, host_path: &Path) -> GitPathClass {
        let dot_git = self.checkout_root.join(".git");
        if self.kind == CheckoutKind::Linked {
            if fold(host_path) == fold(&dot_git) {
                return GitPathClass::StructuralLinkage;
            }
            if within(host_path, &self.own_admin) {
                let rest = host_path
                    .strip_prefix(&self.own_admin)
                    .unwrap_or(Path::new(""));
                return match rest.components().next() {
                    None => GitPathClass::StructuralLinkage,
                    Some(c)
                        if rest.components().count() == 1
                            && (c.as_os_str() == "gitdir" || c.as_os_str() == "commondir") =>
                    {
                        GitPathClass::StructuralLinkage
                    }
                    Some(_) => GitPathClass::OwnOperational,
                };
            }
        }
        if !within(host_path, &self.common_dir) {
            return GitPathClass::Outside;
        }
        let rest = host_path
            .strip_prefix(&self.common_dir)
            .unwrap_or(Path::new(""));
        let mut parts = rest
            .components()
            .map(|c| c.as_os_str().to_string_lossy().into_owned());
        let Some(first) = parts.next() else {
            return GitPathClass::StructuralLinkage;
        };
        let own_main = self.kind == CheckoutKind::Main;
        let main_state = if own_main {
            GitPathClass::OwnOperational
        } else {
            GitPathClass::MainAdmin
        };
        match first.as_str() {
            "worktrees" => match parts.next() {
                None => GitPathClass::Registry,
                Some(_) => GitPathClass::ForeignAdmin,
            },
            "refs" => match parts.next() {
                Some(ns) if PER_WORKTREE_REF_DIRS.contains(&ns.as_str()) => main_state,
                _ => GitPathClass::SharedStore,
            },
            "logs" => match parts.next() {
                Some(ns) if ns == "refs" => GitPathClass::SharedStore,
                None => GitPathClass::CommonConfig,
                Some(_) => main_state,
            },
            "info" => match parts.next() {
                Some(name) if name == "sparse-checkout" => main_state,
                _ => GitPathClass::CommonConfig,
            },
            name if MAIN_OPERATIONAL_ENTRIES.contains(&name) => main_state,
            name if name.starts_with("sharedindex.") => main_state,
            name if SHARED_ROOT_ENTRIES.contains(&name) => GitPathClass::SharedStore,
            _ => GitPathClass::CommonConfig,
        }
    }

    /// Derive the mount plan. Pure: `present` is the host observation of
    /// optional sources. A writable main checkout needs its registry
    /// directory to exist (see [`ensure_registry_dir`]).
    pub fn plan(
        &self,
        workspace_guest: &Path,
        access: WorkspaceAccess,
        present: &PresentOptionalPaths,
    ) -> Result<ProtectedGitMounts, GitLayoutError> {
        if !crate::data::workspace::is_normalized_guest_path(workspace_guest) {
            return Err(unsupported(
                workspace_guest,
                "the guest workspace path must be absolute",
            ));
        }
        let mut mounts = Vec::new();
        let mut add = |host: PathBuf, guest: PathBuf, rw: bool, role, kind| {
            mounts.push(ProtectedGitMount {
                host,
                guest,
                permission: if rw {
                    OverlayPermission::ReadWrite
                } else {
                    OverlayPermission::ReadOnly
                },
                role,
                kind,
            })
        };
        let writable = !access.is_read_only();
        let c = &self.common_dir;
        match (self.kind, writable) {
            (CheckoutKind::Main, false) => {}
            (CheckoutKind::Main, true) => {
                if !present.registry {
                    return Err(unsupported(
                        &self.registry,
                        "the worktree registry must exist before a writable launch",
                    ));
                }
                let dot_git = crate::data::project::paths::guest_path_join(
                    workspace_guest,
                    Path::new(".git"),
                );
                add(
                    c.clone(),
                    dot_git.clone(),
                    true,
                    GitMountRole::DotGitPin,
                    GitMountKind::Directory,
                );
                add(
                    self.registry.clone(),
                    crate::data::project::paths::guest_path_join(&dot_git, Path::new("worktrees")),
                    false,
                    GitMountRole::Registry,
                    GitMountKind::Directory,
                );
            }
            (CheckoutKind::Linked, false) => {
                add(
                    c.clone(),
                    c.clone(),
                    false,
                    GitMountRole::CommonView,
                    GitMountKind::Directory,
                );
            }
            (CheckoutKind::Linked, true) => {
                // Linked mounts other than the pointer live at their
                // host-absolute path, where the pointer and `commondir` lead.
                let same = |p: PathBuf| (p.clone(), p);
                let pointer = self.checkout_root.join(".git");
                let guest_pointer = crate::data::project::paths::guest_path_join(
                    workspace_guest,
                    Path::new(".git"),
                );
                if pointer != guest_pointer {
                    // Derive this from the authorized checkout, never the contents
                    // of gitdir. Only the pointer file is visible at the second path.
                    if overlaps(&pointer, workspace_guest) {
                        return Err(unsupported(
                            &pointer,
                            "Git backlink would shadow the workspace",
                        ));
                    }
                    add(
                        pointer.clone(),
                        pointer.clone(),
                        false,
                        GitMountRole::BacklinkTarget,
                        GitMountKind::File,
                    );
                }
                add(
                    pointer,
                    guest_pointer,
                    false,
                    GitMountRole::CheckoutPointer,
                    GitMountKind::File,
                );
                add(
                    c.clone(),
                    c.clone(),
                    false,
                    GitMountRole::CommonView,
                    GitMountKind::Directory,
                );
                let dir = GitMountKind::Directory;
                let (h, g) = same(c.join("objects"));
                add(h, g, true, GitMountRole::SharedObjects, dir);
                let (h, g) = same(c.join("refs"));
                add(h, g, true, GitMountRole::SharedRefs, dir);
                if present.logs_refs {
                    let (h, g) = same(c.join("logs").join("refs"));
                    add(h, g, true, GitMountRole::SharedRefLogs, dir);
                }
                if present.reftable {
                    let (h, g) = same(c.join("reftable"));
                    add(h, g, true, GitMountRole::SharedReftable, dir);
                }
                if present.lfs {
                    let (h, g) = same(c.join("lfs"));
                    add(h, g, true, GitMountRole::SharedLfs, dir);
                }
                for (ns, here) in [
                    ("bisect", present.main_bisect_refs),
                    ("worktree", present.main_worktree_refs),
                    ("rewritten", present.main_rewritten_refs),
                ] {
                    if here {
                        let (h, g) = same(c.join("refs").join(ns));
                        add(h, g, false, GitMountRole::MainPerWorktreeRefs, dir);
                    }
                }
                let (h, g) = same(self.own_admin.clone());
                add(h, g, true, GitMountRole::OwnAdmin, dir);
                let (h, g) = same(self.own_admin.join("gitdir"));
                add(h, g, false, GitMountRole::OwnGitdirLink, GitMountKind::File);
                let (h, g) = same(self.own_admin.join("commondir"));
                add(
                    h,
                    g,
                    false,
                    GitMountRole::OwnCommondirLink,
                    GitMountKind::File,
                );
            }
        }
        // Parents before children: a prefix always sorts first.
        mounts.sort_by(|a, b| a.guest.cmp(&b.guest));
        let mut present = present.clone();
        if self.kind != CheckoutKind::Main || !writable {
            present.registry_identity = None;
        }
        Ok(ProtectedGitMounts {
            version: PROTECTED_GIT_PLAN_VERSION,
            layout: self.clone(),
            workspace_guest: workspace_guest.to_path_buf(),
            access,
            present,
            mounts,
        })
    }
}

fn ref_storage(common: &Path) -> RefStorage {
    if real_dir(&common.join("reftable")) {
        RefStorage::Reftable
    } else {
        RefStorage::Files
    }
}

impl PresentOptionalPaths {
    /// Observe which optional sources of `layout` exist now. Optional
    /// sources must be real directories; a symlink in their place is
    /// treated as absent and so stays inside the read-only common view.
    pub fn observe(layout: &ProtectedGitLayout) -> Self {
        let c = layout.common_dir();
        let registry = real_dir(layout.registry());
        Self {
            registry,
            logs_refs: real_dir(&c.join("logs")) && real_dir(&c.join("logs").join("refs")),
            reftable: real_dir(&c.join("reftable")),
            lfs: real_dir(&c.join("lfs")),
            main_bisect_refs: real_dir(&c.join("refs").join("bisect")),
            main_worktree_refs: real_dir(&c.join("refs").join("worktree")),
            main_rewritten_refs: real_dir(&c.join("refs").join("rewritten")),
            registry_identity: if registry && layout.kind() == CheckoutKind::Main {
                SourceIdentity::of(layout.registry()).ok().flatten()
            } else {
                None
            },
        }
    }
}

/// Create the empty `worktrees` registry of a main checkout when it is
/// absent, so the registry mount has something to attach to (design D2).
/// Plain `mkdir` with default permissions; never removed, never registers
/// anything. Linked layouts and an existing registry are left untouched.
pub fn ensure_registry_dir(layout: &ProtectedGitLayout) -> Result<(), GitLayoutError> {
    if layout.kind() != CheckoutKind::Main {
        return Ok(());
    }
    let registry = layout.registry();
    match std::fs::create_dir(registry) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
        Err(e) => {
            return Err(unsupported(
                registry,
                format!("cannot create the worktree registry directory: {e}"),
            ));
        }
    }
    if !real_dir(registry) {
        return Err(unsupported(
            registry,
            "the worktree registry is not a real directory",
        ));
    }
    Ok(())
}

/// The protection identity of a container that mounts `plans` (in binding
/// order). `<version>:none` when the launch has no Git view.
pub fn git_protection_identity(plans: &[ProtectedGitMounts]) -> String {
    match plans {
        [] => format!("{PROTECTED_GIT_PLAN_VERSION}:none"),
        [one] => one.identity(),
        many => format!(
            "{PROTECTED_GIT_PLAN_VERSION}:{}",
            crate::data::fs::hash::sha256_hex(
                many.iter()
                    .map(ProtectedGitMounts::identity)
                    .collect::<Vec<_>>()
                    .join("\n")
            )
        ),
    }
}

impl ProtectedGitMounts {
    /// Identity at an explicit container reuse boundary. This checks the
    /// registry/source identity; it never runs Git or repairs metadata.
    pub fn verify_reuse(&self) -> Result<(), GitLayoutError> {
        let mismatch = || {
            unsupported(self.layout.checkout_root(), "Git protection identity changed; stop and recreate the container (the checkout is kept)")
        };
        if self.version != PROTECTED_GIT_PLAN_VERSION {
            return Err(mismatch());
        }
        if self.layout.kind() == CheckoutKind::Main && !self.access.is_read_only() {
            let identity = SourceIdentity::of(self.layout.registry()).map_err(|_| mismatch())?;
            if identity != self.present.registry_identity {
                return Err(mismatch());
            }
        }
        Ok(())
    }

    pub fn version(&self) -> u32 {
        self.version
    }
    pub fn layout(&self) -> &ProtectedGitLayout {
        &self.layout
    }
    pub fn workspace_guest(&self) -> &Path {
        &self.workspace_guest
    }
    pub fn access(&self) -> WorkspaceAccess {
        self.access
    }
    /// Plan mounts, parent first. Excludes the workspace mount itself.
    pub fn mounts(&self) -> &[ProtectedGitMount] {
        &self.mounts
    }
    /// Whether the plan relies on nested read-only directory or file mounts
    /// over a writable parent (`Capabilities`' protected Git view). A
    /// read-only plan never does.
    pub fn needs_nested_protection(&self) -> bool {
        !self.access.is_read_only() && !self.mounts.is_empty()
    }
    /// The workspace mount this plan belongs to.
    pub fn workspace_permission(&self) -> OverlayPermission {
        if self.access.is_read_only() {
            OverlayPermission::ReadOnly
        } else {
            OverlayPermission::ReadWrite
        }
    }

    /// The same layout planned for `access` (read-only collapses the plan).
    pub fn with_access(&self, access: WorkspaceAccess) -> Result<Self, GitLayoutError> {
        if access == self.access {
            return Ok(self.clone());
        }
        self.layout
            .plan(&self.workspace_guest, access, &self.present)
    }

    /// The same layout at another guest workspace path (named projects
    /// place each repository under `/workspace/repos/<slug>`).
    pub fn at_guest(&self, workspace_guest: &Path) -> Result<Self, GitLayoutError> {
        self.layout
            .plan(workspace_guest, self.access, &self.present)
    }

    /// Whether `host` (canonical) equals, contains or lies inside one of the
    /// layout's protected roots.
    pub fn aliases_protected(&self, canonical_host: &Path) -> bool {
        self.layout
            .protected_roots()
            .iter()
            .any(|root| overlaps(canonical_host, root))
    }

    /// Whether `m` is exactly one of the plan's mounts.
    pub fn is_plan_mount(&self, m: MountRef<'_>) -> bool {
        self.mounts.iter().any(|p| p.as_ref() == m)
    }

    /// Whether `m` is exactly this plan's workspace mount. The host side is
    /// compared canonically (callers spell the workspace lexically).
    pub fn is_workspace_mount(&self, m: MountRef<'_>) -> bool {
        m.guest == self.workspace_guest
            && m.permission == self.workspace_permission()
            && canonical(m.host).as_deref().unwrap_or(m.host) == self.layout.checkout_root
    }

    fn role_of(&self, m: MountRef<'_>) -> Option<Option<GitMountRole>> {
        if self.is_workspace_mount(m) {
            return Some(None);
        }
        self.mounts
            .iter()
            .find(|p| p.as_ref() == m)
            .map(|p| Some(p.role))
    }

    /// The backlink target shares a source with the workspace's read-only
    /// pointer. Only these exact plan members may overlap on the host.
    pub fn allows_pair(&self, a: MountRef<'_>, b: MountRef<'_>) -> bool {
        use GitMountRole::{BacklinkTarget, CheckoutPointer};
        let backlink = Some(Some(BacklinkTarget));
        let workspace_or_pointer = |role| matches!(role, Some(None | Some(CheckoutPointer)));
        let (left, right) = (self.role_of(a), self.role_of(b));
        (left == backlink && workspace_or_pointer(right))
            || (right == backlink && workspace_or_pointer(left))
            || self.allows_nested(a, b)
    }

    /// The narrow nested-mount exception: `a` and `b` (in either order) are
    /// both this plan's own mounts (byte-equal to plan entries, or exactly
    /// the owning workspace mount), one nests inside the other, and every
    /// step of the chain between them is an allowed parent/child role pair
    /// whose child host source is the parent's plus the same suffix as the
    /// guest paths (no re-rooting). Mounts of other plans, user overlays,
    /// settings, context and output mounts never satisfy it.
    pub fn allows_nested(&self, a: MountRef<'_>, b: MountRef<'_>) -> bool {
        let (outer, inner) = if a.guest != b.guest && b.guest.starts_with(a.guest) {
            (a, b)
        } else if a.guest != b.guest && a.guest.starts_with(b.guest) {
            (b, a)
        } else {
            return false;
        };
        let (Some(outer_role), Some(Some(_))) = (self.role_of(outer), self.role_of(inner)) else {
            return false;
        };
        let mut current = inner;
        // Bounded by the number of members: each step moves to a strictly
        // shorter guest path.
        for _ in 0..=self.mounts.len() {
            let Some(parent) = self.direct_parent(current) else {
                return false;
            };
            if !self.allows_ordered(parent, current) {
                return false;
            }
            let reached = match outer_role {
                None => self.role_of(parent) == Some(None),
                Some(_) => parent == outer,
            };
            if reached {
                return true;
            }
            current = parent;
        }
        false
    }

    /// The plan member (plan mount or workspace mount) with the longest guest
    /// path strictly containing `m`'s.
    fn direct_parent(&self, m: MountRef<'_>) -> Option<MountRef<'_>> {
        let workspace = MountRef {
            host: &self.layout.checkout_root,
            guest: &self.workspace_guest,
            permission: self.workspace_permission(),
        };
        self.mounts
            .iter()
            .map(ProtectedGitMount::as_ref)
            .chain(std::iter::once(workspace))
            .filter(|p| p.guest != m.guest && m.guest.starts_with(p.guest))
            .max_by_key(|p| p.guest.components().count())
    }

    fn allows_ordered(&self, parent: MountRef<'_>, child: MountRef<'_>) -> bool {
        let (Some(pr), Some(Some(cr))) = (self.role_of(parent), self.role_of(child)) else {
            return false;
        };
        use GitMountRole as R;
        let pair_ok = matches!(
            (pr, cr),
            (None, R::DotGitPin | R::CheckoutPointer)
                | (Some(R::DotGitPin), R::Registry)
                | (
                    Some(R::CommonView),
                    R::SharedObjects
                        | R::SharedRefs
                        | R::SharedRefLogs
                        | R::SharedReftable
                        | R::SharedLfs
                        | R::OwnAdmin,
                )
                | (Some(R::SharedRefs), R::MainPerWorktreeRefs)
                | (Some(R::OwnAdmin), R::OwnGitdirLink | R::OwnCommondirLink)
        );
        if !pair_ok || child.guest == parent.guest || !child.guest.starts_with(parent.guest) {
            return false;
        }
        let Ok(suffix) = child.guest.strip_prefix(parent.guest) else {
            return false;
        };
        // The workspace mount's host is spelled lexically; plan hosts are
        // canonical.
        let parent_host = canonical(parent.host).unwrap_or_else(|| parent.host.to_path_buf());
        child.host == parent_host.join(suffix)
    }

    /// The access a guest has to `host_path` (canonical) through this plan
    /// and its workspace mount: the most specific mount wins. `None` when
    /// neither exposes it. Used by tests and reviews to state the matrix.
    pub fn effective_permission(&self, host_path: &Path) -> Option<OverlayPermission> {
        let mut best: Option<(usize, OverlayPermission)> = None;
        let mut consider = |source: &Path, kind: GitMountKind, permission| {
            let hit = match kind {
                GitMountKind::File => host_path == source,
                GitMountKind::Directory => host_path.starts_with(source),
            };
            let depth = source.components().count();
            if hit && best.is_none_or(|(d, _)| depth >= d) {
                best = Some((depth, permission));
            }
        };
        consider(
            &self.layout.checkout_root,
            GitMountKind::Directory,
            self.workspace_permission(),
        );
        for m in &self.mounts {
            consider(&m.host, m.kind, m.permission);
        }
        best.map(|(_, p)| p)
    }

    /// `"<version>:<sha256>"` over the layout, access, guest path, every
    /// mount and (main checkout) the registry directory's identity.
    pub fn identity(&self) -> String {
        let mut text = format!(
            "v={}\nkind={:?}\nroot={}\ncommon={}\nadmin={}\nrefs={:?}\nguest={}\naccess={:?}\nregistry={:?}\n",
            self.version,
            self.layout.kind,
            self.layout.checkout_root.display(),
            self.layout.common_dir.display(),
            self.layout.own_admin.display(),
            self.layout.ref_storage,
            self.workspace_guest.display(),
            self.access,
            self.present.registry_identity,
        );
        for m in &self.mounts {
            text.push_str(&format!(
                "{:?}\t{:?}\t{:?}\t{}\t{}\n",
                m.role,
                m.kind,
                m.permission,
                m.host.display(),
                m.guest.display()
            ));
        }
        format!(
            "{}:{}",
            self.version,
            crate::data::fs::hash::sha256_hex(text.as_bytes())
        )
    }
}

#[cfg(test)]
#[path = "git_layout_tests.rs"]
pub(crate) mod tests;
