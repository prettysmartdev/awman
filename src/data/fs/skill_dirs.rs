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
/// These conventions are advisory when an adapter declares no discovery paths.
pub const REPOSITORY_SKILL_DISCOVERY_PATHS: &[&str] = &[
    ".pi/skills",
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

/// Declared paths, or known conventions for an unknown adapter.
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

/// Resolves global and per-repo skill directories.
#[derive(Debug, Clone)]
pub struct SkillDirs {
    global_home: TrustedBase,
    selected_dir: Option<PathBuf>,
    selection_warnings: Vec<crate::data::skill_warning::SkillWarning>,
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
        Self::from_setup_selection(
            env,
            select_setup_source(SetupSelectionInput {
                setup_root: root,
                setup_dir: None,
                repo_skill_discovery: None,
                repo_label: "primary",
            }),
        )
    }

    pub fn from_setup_selection(
        env: &EnvSnapshot,
        selection: SetupSelection,
    ) -> Result<Self, DataError> {
        let mut dirs = Self::from_env(env, None)?;
        dirs.selected_dir = selection.selected;
        dirs.selection_warnings = selection.warnings;
        Ok(dirs)
    }

    /// Same as [`from_process_env`] but reads from a supplied env snapshot.
    pub fn from_env(env: &EnvSnapshot, git_root: Option<PathBuf>) -> Result<Self, DataError> {
        let global_home = crate::data::fs::data_paths::data_home(env)?;
        Ok(Self {
            global_home,
            selected_dir: git_root.as_deref().map(Self::repo_dir_for),
            selection_warnings: Vec::new(),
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
    /// setup uses the setup-source selection order.
    pub fn repo_dir(&self) -> Option<PathBuf> {
        self.selected_dir.clone()
    }

    /// Path to the per-repo skills directory, given an explicit git root.
    pub fn repo_dir_for(git_root: &Path) -> PathBuf {
        git_root.join(".claude").join(REPO_SKILLS_SUBDIR)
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

mod discovery;
pub use discovery::{
    host_skill_present, repository_inventory, select_setup_source, DiscoveredFolder,
    SetupSelection, SetupSelectionInput,
};

mod resolved;
pub(crate) use resolved::read_host_file;
pub use resolved::{delivered_collision, skill_precedence, ResolvedSkills};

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
            None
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
