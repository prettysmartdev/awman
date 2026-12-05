//! Project policy and orchestration live at Layer 2; Layer 0 owns records and plans.
pub mod launch_plan;
pub mod ops;
pub mod session;
pub mod setup;

// WI 0118: project management, launch preparation, admission and recovery.
pub mod actions;
pub mod admission;
pub(crate) mod agent_launch;
pub mod approval_diff;
pub mod authoring;
pub mod editor;
pub mod lease_reconcile;
pub mod management;
pub mod publication;
pub mod selector;
pub mod skills;
pub mod worktree_guard;
