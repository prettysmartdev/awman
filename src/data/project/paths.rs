use super::RepoSlug;
use std::path::PathBuf;
pub const PROJECT_REPOS_GUEST_ROOT: &str = "/workspace/repos";
pub const PROJECT_SETUP_GUEST_PATH: &str = "/awman/project";
pub const PROJECT_CONTEXT_GUEST_PATH: &str = "/awman/context/project";
pub const SECONDARY_REPO_CONTEXT_GUEST_ROOT: &str = "/awman/context/repos";
pub const PROJECT_PROMPT_CARRIER_GUEST_PATH: &str = "/awman/prompt";
pub fn repo_guest_path(slug: &RepoSlug) -> PathBuf {
    PathBuf::from(PROJECT_REPOS_GUEST_ROOT).join(slug.as_str())
}
pub fn secondary_repo_context_guest_path(slug: &RepoSlug) -> PathBuf {
    PathBuf::from(SECONDARY_REPO_CONTEXT_GUEST_ROOT).join(slug.as_str())
}
