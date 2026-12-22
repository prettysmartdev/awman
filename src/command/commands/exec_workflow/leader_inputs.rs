//! Start-of-run inputs for a dynamic leader without a work item.

use super::*;

/// All information resolved by the caller before starting a detached leader.
/// The durable context is supplied independently on the command.
pub(crate) struct LeaderInputs {
    pub label: String,
    pub prompt: String,
    pub choice: crate::command::commands::workflow_preflight::LeaderChoice,
    pub offered_agents: Vec<String>,
    pub admitted_definitions: crate::command::commands::workflow_admission::AdmittedDefinitions,
    pub collected_overlays: crate::command::commands::CollectedOverlays,
    pub leader_mounts: Vec<crate::engine::overlay::DirectorySpec>,
    pub ssh_directories: Vec<crate::engine::overlay::DirectorySpec>,
    pub context_overlays: Vec<crate::engine::overlay::ContextOverlay>,
    pub system_prompt: Option<String>,
    pub project_plan: Option<Arc<crate::data::project::ResolvedProjectWorkspace>>,
    pub image_root: PathBuf,
    /// Agents whose image preparation and CLI checks already completed.
    pub prepared_agents: Vec<String>,
}

pub(crate) type WorkflowStarted = Arc<dyn Fn(&Path, &Path) + Send + Sync>;
