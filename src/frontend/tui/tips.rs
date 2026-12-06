//! TUI key tips for the agents dashboard footer.
//!
//! Core tips (`src/command/commands/agents/tips.rs`) name only commands,
//! because every interface shows them. The TUI adds these key tips itself.
//! Reviewed with the core tips before every release.

pub const TIPS: &[&str] = &[
    // ── Tabs and windows ─────────────────────────────────────────────────────
    "Press Ctrl+T in the TUI to open a new tab with its own working directory.",
    "Use Ctrl+A and Ctrl+D to switch between tabs in the TUI.",
    "In the New Tab dialog (Ctrl+T), press Ctrl+S to open a squad tab.",
    "Press Ctrl+M to cycle the container window through maximized, minimized and hidden.",
    "Press Ctrl+\\ to detach from a container view without sending anything to the agent.",
    "Press Ctrl+S to move focus to the next running container when several are running.",
    "A yellow tab or container bar means the agent has been silent for over 30 seconds.",
    "Press Ctrl+Q to open the work queue panel when `tui.worker.enabled` is on.",
    "Press Ctrl+G to toggle the Git sidebar with live staged and unstaged changes.",
    "Press Ctrl+, anywhere in the TUI to open the config editor.",
    // ── Command box and output ───────────────────────────────────────────────
    "Click and drag to select output, then press Ctrl+Y to copy it.",
    "Press the Up arrow in the command box to focus the execution window.",
    "In the execution window, press `b` / `e` to jump to the beginning / end of output.",
    "In the execution window, press `l` to expand or collapse awman's status log.",
    "Press Tab in the command box to cycle through command and flag suggestions.",
    "Press `q` in an empty command box to quit, or Ctrl+C to open the quit dialog.",
    // ── Workflows and squad ──────────────────────────────────────────────────
    "Press Ctrl+W during a workflow to open the workflow control board.",
    "Press Ctrl+O to minimize or maximize the workflow overview.",
    "Use Shift+← / Shift+→ to scroll workflow stages that don't fit on screen.",
    "Press `a` on a squad task card to follow its current run across workflow steps.",
];

/// The footer tip for one dashboard run: either the core tip or a TUI key tip.
///
/// Derived from the core tip, which core picks once per run, so a watched
/// dashboard keeps one tip instead of flickering between them.
pub fn dashboard_tip(core_tip: &str) -> &str {
    let total = crate::command::commands::agents::tips::TIPS.len() + TIPS.len();
    let seed = core_tip.bytes().fold(0usize, |acc, b| {
        acc.wrapping_mul(31).wrapping_add(usize::from(b))
    });
    TIPS.get(seed % total).copied().unwrap_or(core_tip)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::command::commands::agents::tips::TIPS as CORE_TIPS;

    #[test]
    fn dashboard_tip_is_stable_and_draws_from_both_lists() {
        let mut saw_core = false;
        let mut saw_tui = false;
        for core in CORE_TIPS {
            let tip = dashboard_tip(core);
            assert_eq!(tip, dashboard_tip(core));
            saw_core |= tip == *core;
            saw_tui |= TIPS.contains(&tip);
        }
        assert!(saw_core && saw_tui);
    }
}
