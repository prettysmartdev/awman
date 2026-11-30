use super::RepoSlug;
use std::path::{Path, PathBuf};
pub const PROJECT_REPOS_GUEST_ROOT: &str = "/workspace/repos";
pub const PROJECT_SETUP_GUEST_PATH: &str = "/awman/project";
pub const PROJECT_CONTEXT_GUEST_PATH: &str = "/awman/context/project";
pub const SECONDARY_REPO_CONTEXT_GUEST_ROOT: &str = "/awman/context/repos";
pub const PROJECT_PROMPT_CARRIER_GUEST_PATH: &str = "/awman/prompt";
/// Join a container path with a relative path using container separators on every host.
pub fn guest_path_join(base: &Path, child: &Path) -> PathBuf {
    let mut path = base.to_string_lossy().into_owned();
    for component in child.components() {
        path.push('/');
        path.push_str(&component.as_os_str().to_string_lossy());
    }
    PathBuf::from(path)
}
pub fn repo_guest_path(slug: &RepoSlug) -> PathBuf {
    guest_path_join(
        Path::new(PROJECT_REPOS_GUEST_ROOT),
        Path::new(slug.as_str()),
    )
}
pub fn secondary_repo_context_guest_path(slug: &RepoSlug) -> PathBuf {
    guest_path_join(
        Path::new(SECONDARY_REPO_CONTEXT_GUEST_ROOT),
        Path::new(slug.as_str()),
    )
}
