//! Durable inputs for finishing cancelled teardown after a daemon restart.
//! Stored outside the agent mount; overlays remain specifications, never
//! resolved credential contents or ephemeral credential-file paths.

use crate::data::config::overlays::{OverlayPermission, TypedOverlay};
use crate::data::workflow_definition::Workflow;
use serde::{Deserialize, Serialize};
use std::path::PathBuf;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WorkflowCleanup {
    pub workflow: Workflow,
    pub work_item: Option<(u32, String)>,
    #[serde(default)]
    pub work_item_context: Option<crate::data::workflow_prompt_template::WorkItemContext>,
    pub workdir: PathBuf,
    pub mount_path: PathBuf,
    pub state_root: Option<PathBuf>,
    pub image: String,
    pub cli_overlays: Vec<TypedOverlay>,
    /// Legacy input retained for decoding only. Never mounted as stored;
    /// phase recovery re-derives the protected view from the session.
    pub worktree_git_mount: Option<(PathBuf, PathBuf, OverlayPermission)>,
    /// Named projects (WI 0045): the invocation's persisted workspace plan
    /// (`ResolvedProjectWorkspace::to_persisted`). Recovery decodes it, which
    /// rechecks every saved source identity, and reuses the same binding map.
    /// Absent for Default runs; legacy records keep their meaning.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project_plan: Option<String>,
}
