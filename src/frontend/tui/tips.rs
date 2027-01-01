//! TUI key tips for the agents dashboard footer.
//!
//! Core tips (`src/command/commands/agents/tips.rs`) name only commands,
//! because every interface shows them. The TUI adds these key tips itself.
//! Reviewed with the core tips before every release.

pub const TIPS: &[&str] = &[
    // ── Tabs and windows ─────────────────────────────────────────────────────
    "In a named project, Ctrl+T opens a tab in the primary repository without a picker.",
    "Use Ctrl+A and Ctrl+D to switch between tabs in the TUI.",
    "Press Ctrl+P and pick Squad to see your squad dashboard and every running task.",
    "Press Ctrl+M to cycle the container window through maximized, minimized and hidden.",
    "Press Ctrl+\\ to detach from a container view without sending anything to the agent.",
    "Press Ctrl+S to move focus to the next running container when several are running.",
    "Look for a yellow tab to spot a stuck agent.",
    "Press Ctrl+Q to open the work queue panel when `tui.worker.enabled` is on.",
    "Press Ctrl+G to toggle the Git sidebar with live staged and unstaged changes.",
    "Press Ctrl+, anywhere in the TUI to open the config editor.",
    "Press Ctrl+P to create your first project or select an existing one.",
    "Repeated Ctrl+P cycles projects; use the arrow keys to select Squad.",
    "While selecting a project, press Ctrl+E to review its repositories and settings.",
    "In Project settings, press Ctrl+N to add an agent to `agents.flags` or append guidance.",
    "Use Alt+PgUp and Alt+PgDn to read long explanations in Project settings.",
    "In a tab with project-owned setup, run `new skill --project` to create a project skill.",
    "When host settings exceed a limit, press `s` to inspect sizes or `x` to exclude paths.",
    "After adjusting host settings, press `o` to retry once or `v` to save and retry.",
    // ── Command box and output ───────────────────────────────────────────────
    "Click and drag to select output, then press Ctrl+Y to copy it.",
    "Press the Up arrow in the command box to focus the execution window.",
    "In the execution window, press `b` / `e` to jump to the beginning / end of output.",
    "In the execution window, press `l` to check the status log for skill warnings.",
    "Press Tab in the command box to cycle through command and flag suggestions.",
    "Press `q` in an empty command box on an idle tab to open the quit dialog.",
    // ── Workflows and squad ──────────────────────────────────────────────────
    "Press Ctrl+W during a workflow to open the workflow control board.",
    "At the names review, press `n` to edit branch and worktree names or Enter to accept them.",
    "Press Esc to cancel the on-screen agent's yolo countdown and leave it running.",
    "Press Ctrl+O to minimize or maximize the workflow overview.",
    "Use Shift+← / Shift+→ to scroll workflow stages that don't fit on screen.",
    "In the Squad group, press Ctrl+T to create a squad task.",
    "Quitting the TUI leaves squad tasks running; closing a running task's tab stops it for everyone.",
    "On a squad task card, press Enter for details, `h` for history or `e` to edit it.",
];

/// The footer tip for one dashboard run, drawn from the core tips followed by
/// the TUI key tips with the seed core published for the run, so a watched
/// dashboard keeps one tip instead of flickering between them.
pub fn dashboard_tip(seed: u64) -> &'static str {
    let core = crate::command::commands::agents::tips::TIPS;
    let index = (seed % (core.len() + TIPS.len()) as u64) as usize;
    core.get(index)
        .or_else(|| TIPS.get(index - core.len()))
        .copied()
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::command::commands::agents::tips::TIPS as CORE_TIPS;

    #[test]
    fn dashboard_tip_indexes_the_combined_list() {
        let total = (CORE_TIPS.len() + TIPS.len()) as u64;
        assert_eq!(dashboard_tip(0), CORE_TIPS[0]);
        assert_eq!(dashboard_tip(CORE_TIPS.len() as u64), TIPS[0]);
        assert_eq!(dashboard_tip(total - 1), TIPS[TIPS.len() - 1]);
        assert_eq!(dashboard_tip(total), CORE_TIPS[0]);
    }
}
