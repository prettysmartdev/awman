//! Typed access to the global library and one selected setup skill directory.

use std::path::{Path, PathBuf};

use crate::data::config::env::{Env, EnvSnapshot};
use crate::data::error::DataError;
use crate::data::fs::path_guard::TrustedBase;
use crate::data::fs::skill_library::read_library_meta;

/// Directory name for global skills under the global home.
pub const GLOBAL_SKILLS_SUBDIR: &str = "skills";

/// Directory name for per-repo skills under `<git_root>/.claude/`.
pub const REPO_SKILLS_SUBDIR: &str = "skills";

/// Directory name, under the global skills directory, holding pulled skill
/// libraries (e.g. `~/.awman/skills/.library/<slug>/`).
pub const LIBRARY_SUBDIR: &str = ".library";

/// Repository-relative skill directories that coding-agent CLIs discover in
/// a working tree (and its ancestors), by any first-party agent's convention.
/// Named-project launches isolate a competing one in a bound repository; see
/// [`SkillDirs::repository_discovery`].
pub const REPOSITORY_SKILL_DISCOVERY_PATHS: &[&str] = &[
    ".claude/skills",
    ".agents/skills",
    ".agent/skills",
    ".codex/skills",
    ".opencode/skill",
    ".opencode/skills",
    ".cursor/skills",
    ".github/skills",
    ".copilot/skills",
    ".cline/skills",
    ".clinerules/skills",
    ".gemini/skills",
];

/// The directories a launch's skill discovery covers: every repository root,
/// plus each directory from a root down to the working directory `cwd` when
/// it lies inside one (a CLI also searches the cwd and its ancestors).
pub fn discovery_directories<'a>(
    roots: impl IntoIterator<Item = &'a Path>,
    cwd: Option<&Path>,
) -> Vec<PathBuf> {
    let roots: Vec<PathBuf> = roots.into_iter().map(Path::to_path_buf).collect();
    let mut directories = roots.clone();
    if let Some(cwd) = cwd {
        for root in &roots {
            let Ok(relative) = cwd.strip_prefix(root) else {
                continue;
            };
            let mut cursor = root.clone();
            for component in relative.components() {
                let std::path::Component::Normal(name) = component else {
                    break;
                };
                cursor.push(name);
                if !directories.contains(&cursor) {
                    directories.push(cursor.clone());
                }
            }
        }
    }
    directories
}

/// Candidate paths are also retained for the final launch check, including
/// locations that do not yet exist when options are prepared.
pub(crate) fn repository_discovery_paths(
    discovery: Option<&[String]>,
    native_home: Option<&Path>,
) -> Vec<PathBuf> {
    let mut paths: Vec<PathBuf> = match discovery {
        Some(known) => known.iter().map(PathBuf::from).collect(),
        None => REPOSITORY_SKILL_DISCOVERY_PATHS
            .iter()
            .map(PathBuf::from)
            .collect(),
    };
    if let Some(native_home) = native_home {
        if !paths.iter().any(|path| path == native_home) {
            paths.push(native_home.to_path_buf());
        }
    }
    paths
}

/// Enumerate without following links. Both option preparation and the final
/// backend check use this reader so a new competing source cannot go unseen.
pub(crate) fn repository_sources(
    directories: &[PathBuf],
    paths: &[PathBuf],
) -> Result<Vec<PathBuf>, DataError> {
    for relative in paths {
        validate_native_relative(relative)?;
    }
    let mut sources = Vec::new();
    for root in directories {
        for relative in paths {
            let path = root.join(relative);
            if native_dir_exists(root, relative)? && !sources.contains(&path) {
                sources.push(path);
            }
        }
    }
    Ok(sources)
}

/// Resolves global and per-repo skill directories.
#[derive(Debug, Clone)]
pub struct SkillDirs {
    global_home: TrustedBase,
    selected_dir: Option<PathBuf>,
}

impl SkillDirs {
    /// Construct from the current process environment, resolving the global
    /// home via `AWMAN_HOME` (when set) or `$HOME/.awman`.
    pub fn from_process_env(git_root: Option<PathBuf>) -> Result<Self, DataError> {
        Self::from_env(&Env::from_process(), git_root)
    }

    /// Discovery for a typed setup root: the repository checkout, or a
    /// project-owned folder whose `.awman/` holds the project's artifacts.
    /// Exactly one setup root is searched; a sibling bound repository's
    /// artifacts are never discovered.
    pub fn from_setup_root(
        env: &EnvSnapshot,
        root: &crate::data::project::SetupRoot,
    ) -> Result<Self, DataError> {
        let mut dirs = Self::from_env(env, None)?;
        dirs.selected_dir = Some(match root {
            crate::data::project::SetupRoot::Repo { root } => Self::repo_dir_for(root),
            crate::data::project::SetupRoot::Project { .. } => root.skills_dir(),
        });
        Ok(dirs)
    }

    /// Same as [`from_process_env`] but reads from a supplied env snapshot.
    pub fn from_env(env: &EnvSnapshot, git_root: Option<PathBuf>) -> Result<Self, DataError> {
        let global_home = crate::data::fs::data_paths::data_home(env)?;
        Ok(Self {
            global_home,
            selected_dir: git_root.as_deref().map(Self::repo_dir_for),
        })
    }

    /// Path to the global skills directory: host-owned, beneath the data
    /// home's trusted base.
    pub fn global_dir(&self) -> TrustedBase {
        self.global_home.beneath(GLOBAL_SKILLS_SUBDIR)
    }

    /// Where reads of the guest-writable setup source pin files on hosts
    /// without `O_PATH`: awman's own `<data home>/tmp`, never a directory a
    /// container can write. Linux pins through `O_PATH` and never stages, so
    /// the directory is only created where it is used.
    fn pin_staging(&self) -> Result<PathBuf, DataError> {
        let staging = self.global_home.join("tmp");
        #[cfg(not(target_os = "linux"))]
        crate::data::fs::private_files::create_private_dir(&staging)?;
        Ok(staging)
    }

    /// Selected setup's skill directory (the historical method name is kept
    /// for authoring callers). Project setup uses `.awman/skills`; repository
    /// setup uses `.claude/skills`.
    pub fn repo_dir(&self) -> Option<PathBuf> {
        self.selected_dir.clone()
    }

    /// Path to the per-repo skills directory, given an explicit git root.
    pub fn repo_dir_for(git_root: &Path) -> PathBuf {
        git_root.join(".claude").join(REPO_SKILLS_SUBDIR)
    }

    /// A provider that also searches this native path inside repositories
    /// cannot isolate a competing source using a home-directory mount alone.
    /// Refuse that delivery rather than let native discovery override setup.
    pub fn check_native_repo_sources<'a>(
        &self,
        roots: impl IntoIterator<Item = &'a Path>,
        native_relative: &Path,
    ) -> Result<(), DataError> {
        validate_native_relative(native_relative)?;
        for root in roots {
            let candidate = root.join(native_relative);
            // A link or non-directory on the way refuses delivery too.
            if self.selected_dir.as_ref() != Some(&candidate)
                && native_dir_exists(root, native_relative)?
            {
                return Err(DataError::InvalidPath {
                    path: candidate,
                    reason: "skill_delivery_unsupported: repository-native discovery can override the selected setup source; this adapter cannot isolate the competing skill directory; select a project-capable adapter with known discovery rules, or use a Default session".into(),
                });
            }
        }
        Ok(())
    }

    /// Repository skill discovery for a named-project launch across
    /// `directories` (every bound repository root, and each directory between
    /// a root and the launch's working directory).
    ///
    /// The agent's home skills path (`native_home`, where awman delivers
    /// skills) says nothing about where a CLI looks *inside a repository*, so
    /// it is always covered in addition to `discovery`:
    ///
    /// - a known adapter (`discovery` is the agent definition's repository
    ///   discovery paths) gets the existing native directories back, to hide
    ///   with private, read-only mounts;
    /// - an unknown adapter (`None`) cannot mask, so a competing directory
    ///   under any known convention that is not the selected setup source
    ///   refuses the launch, and no masks are returned.
    pub fn repository_discovery(
        &self,
        directories: &[PathBuf],
        discovery: Option<&[String]>,
        native_home: &Path,
    ) -> Result<Vec<PathBuf>, DataError> {
        self.repository_discovery_for(directories, discovery, Some(native_home))
    }

    /// Discovery knowledge is independent of home-directory delivery. An
    /// adapter without a native home path must still refuse competing sources
    /// when its repository discovery rules are unknown.
    pub fn repository_discovery_for(
        &self,
        directories: &[PathBuf],
        discovery: Option<&[String]>,
        native_home: Option<&Path>,
    ) -> Result<Vec<PathBuf>, DataError> {
        let paths = repository_discovery_paths(discovery, native_home);
        if discovery.is_none() {
            for path in paths {
                self.check_native_repo_sources(directories.iter().map(PathBuf::as_path), &path)?;
            }
            return Ok(Vec::new());
        }
        repository_sources(directories, &paths)
    }

    /// Create the global skills directory on disk, if missing.
    pub fn ensure_global(&self) -> Result<PathBuf, DataError> {
        let dir = self.global_dir();
        std::fs::create_dir_all(&dir).map_err(|e| DataError::io(&dir, e))?;
        Ok(dir.into())
    }

    /// Create the per-repo skills directory on disk, if a git root is bound.
    pub fn ensure_repo(&self) -> Result<Option<PathBuf>, DataError> {
        let Some(dir) = self.repo_dir() else {
            return Ok(None);
        };
        std::fs::create_dir_all(&dir).map_err(|e| DataError::io(&dir, e))?;
        Ok(Some(dir))
    }

    /// Path to the root of pulled skill libraries: `~/.awman/skills/.library/`.
    pub fn library_root(&self) -> TrustedBase {
        self.global_dir().beneath(LIBRARY_SUBDIR)
    }

    /// Path to a single pulled skill library: `~/.awman/skills/.library/<slug>/`.
    ///
    /// Does not create, delete, or validate the path; callers must pass an
    /// already-validated slug.
    pub fn library_dir(&self, slug: &str) -> TrustedBase {
        self.library_root().beneath(slug)
    }

    /// List the slugs of all currently-pulled skill libraries, in ascending
    /// slug-sorted order.
    ///
    /// A valid entry is a *real* directory under `.library/` (never a symlink)
    /// whose `.awman.json` can be read and deserialized. Missing `.library/`
    /// returns an empty list. Per-entry read/metadata failures are skipped with
    /// a `tracing::warn!`; a failure to enumerate the root itself also warns
    /// and returns an empty list. Never panics.
    ///
    /// Symlinked entries are deliberately excluded: a refresh hard-resets the
    /// library directory, and following a symlink would let that destructive
    /// operation escape the managed store.
    pub fn list_libraries(&self) -> Vec<String> {
        let root = self.library_root();
        let entries = match std::fs::read_dir(&root) {
            Ok(entries) => entries,
            Err(e) => {
                if e.kind() != std::io::ErrorKind::NotFound {
                    tracing::warn!(
                        "failed to read skill library root {}: {}",
                        root.display(),
                        e
                    );
                }
                return Vec::new();
            }
        };

        let mut slugs = Vec::new();
        for entry in entries {
            let entry = match entry {
                Ok(entry) => entry,
                Err(e) => {
                    tracing::warn!(
                        "failed to read an entry in skill library root {}: {}",
                        root.display(),
                        e
                    );
                    continue;
                }
            };
            let path = entry.path();
            // `DirEntry::file_type` does not traverse symlinks, unlike
            // `Path::is_dir`; a symlinked entry is never a managed library.
            match entry.file_type() {
                Ok(file_type) if file_type.is_symlink() => {
                    tracing::warn!(
                        "skipping symlinked skill library entry at {}; managed libraries must be real directories",
                        path.display()
                    );
                    continue;
                }
                Ok(file_type) if file_type.is_dir() => {}
                Ok(_) => continue,
                Err(e) => {
                    tracing::warn!(
                        "failed to stat skill library entry {}: {}",
                        path.display(),
                        e
                    );
                    continue;
                }
            }
            let Some(name) = entry.file_name().to_str().map(str::to_string) else {
                tracing::warn!(
                    "skipping skill library entry with non-UTF-8 name at {}",
                    path.display()
                );
                continue;
            };
            match read_library_meta(&self.library_dir(&name)) {
                Ok(_) => slugs.push(name),
                Err(e) => {
                    tracing::warn!("skipping invalid skill library '{}': {}", name, e);
                }
            }
        }
        slugs.sort();
        slugs
    }
}

/// Whether `<root>/<relative>` is an existing native skill directory, walked
/// from a held descriptor with no-follow opens: the root is guest-writable,
/// so a link or non-directory on the way refuses delivery rather than being
/// followed (design.md "Host settings delivery").
#[cfg(unix)]
fn native_dir_exists(root: &Path, relative: &Path) -> Result<bool, DataError> {
    use crate::data::fs::safe_tree::platform;
    let classify = |path: PathBuf, error: std::io::Error| match error.raw_os_error() {
        Some(libc::ENOENT) => Ok(false),
        Some(libc::ELOOP | libc::ENOTDIR) => Err(not_a_real_directory(path)),
        _ => Err(DataError::io(&path, error)),
    };
    let mut dir = match platform::context_root(root, false) {
        Ok(dir) => dir,
        Err(error) => return classify(root.to_path_buf(), error),
    };
    let mut cursor = root.to_path_buf();
    for component in relative.components() {
        cursor.push(component);
        dir = match platform::open_dir_at(&dir, component.as_os_str()) {
            Ok(child) => child,
            Err(error) => return classify(cursor, error),
        };
    }
    Ok(true)
}

/// Platforms without descriptor-relative no-follow opens check each
/// component's own metadata.
#[cfg(not(unix))]
fn native_dir_exists(root: &Path, relative: &Path) -> Result<bool, DataError> {
    let mut cursor = root.to_path_buf();
    for component in relative.components() {
        cursor.push(component);
        match std::fs::symlink_metadata(&cursor) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(false),
            Err(e) => return Err(DataError::io(&cursor, e)),
            Ok(meta) if !meta.is_dir() || meta.file_type().is_symlink() => {
                return Err(not_a_real_directory(cursor))
            }
            Ok(_) => {}
        }
    }
    Ok(true)
}

/// A native skills path must be a non-empty run of normal components: it is
/// joined onto guest-writable roots and becomes a mount destination.
fn validate_native_relative(relative: &Path) -> Result<(), DataError> {
    if relative.as_os_str().is_empty()
        || !relative
            .components()
            .all(|c| matches!(c, std::path::Component::Normal(_)))
    {
        return Err(DataError::InvalidPath {
            path: relative.to_path_buf(),
            reason: "skill_delivery_unsupported: invalid native skills path".into(),
        });
    }
    Ok(())
}

fn not_a_real_directory(path: PathBuf) -> DataError {
    DataError::InvalidPath {
        path,
        reason: "skill_delivery_unsupported: native skill paths must be real directories".into(),
    }
}

mod resolved;
pub(crate) use resolved::read_host_file;
pub use resolved::ResolvedSkills;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::data::project::{ProjectDirName, ProjectId, ProjectName, SetupRoot};

    #[test]
    fn setup_skill_paths_select_exactly_one_source() {
        let env = EnvSnapshot::with_overrides([("AWMAN_HOME", "/private/awman")]);
        let repo = SetupRoot::Repo {
            root: "/bound/primary".into(),
        };
        assert_eq!(
            SkillDirs::from_setup_root(&env, &repo).unwrap().repo_dir(),
            Some("/bound/primary/.claude/skills".into())
        );
        let id = ProjectId::new();
        let root = SetupRoot::Project {
            root: "/private/project".into(),
            project_id: id,
            dir_name: ProjectDirName::derive(&ProjectName::parse("Example").unwrap(), id, &[]),
        };
        let dirs = SkillDirs::from_setup_root(&env, &root).unwrap();
        assert_eq!(
            dirs.repo_dir(),
            Some("/private/project/.awman/skills".into())
        );
        assert_eq!(
            dirs.global_dir().as_path(),
            Path::new("/private/awman/skills")
        );
        // The selection cannot encode a list of sibling repositories to search.
        assert_eq!(SkillDirs::from_env(&env, None).unwrap().repo_dir(), None);
    }
}
