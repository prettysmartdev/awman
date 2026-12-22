//! State for the Squad dashboard's task list and its background poller.
//!
//! The one `SquadTabState` belongs to the Squad pseudo-project
//! (`squad_project.rs`), not to any `Tab`. It owns the shared snapshot the
//! poller publishes and the renderer reads, plus the focus/cancel handles
//! that drive polling. It
//! holds NO business logic: every value in `SquadSnapshot` comes from a
//! `TaskGateway` call, and every field here is UI/lifecycle state.

use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex};

use tokio_util::sync::CancellationToken;

use crate::data::fs::task_store::{Run, Task};

/// Snapshot the poller publishes; the renderer only ever reads this.
#[derive(Debug, Clone, Default)]
pub struct SquadSnapshot {
    /// All tasks, from the last successful `list()`.
    pub tasks: Vec<Task>,
    /// Runs for the currently selected task. Populated whenever a
    /// selection exists, so the detail modal opens with history already there.
    pub runs: Vec<Run>,
    /// Identity of the task whose history was fetched, including an empty history.
    pub runs_task: Option<crate::data::ids::TaskId>,
    /// `Some` when the last poll failed. Rendered verbatim as the
    /// "daemon not reachable" state — never replaced by an empty list.
    pub error: Option<String>,
    /// Whether the task list itself could not be fetched. Detail/history
    /// lookup errors must not change the daemon's aggregate task health.
    pub list_failed: bool,
    /// False until the first poll (success or failure) has completed.
    pub loaded: bool,
    /// Historical workflow result tagged with its run identity.
    pub run_workflow: Option<(
        crate::data::fs::task_store::RunId,
        Result<crate::data::fs::RunWorkflow, String>,
    )>,
}

impl SquadSnapshot {
    pub fn runs_for(&self, task_id: &crate::data::ids::TaskId) -> Option<&[Run]> {
        (self.runs_task.as_ref() == Some(task_id)).then_some(self.runs.as_slice())
    }
}

/// Cross-thread snapshot handle: the poll task writes, the renderer reads.
pub type SharedSquadSnapshot = Arc<Mutex<SquadSnapshot>>;

/// Cross-thread handle carrying the currently selected task name.
/// `App::tick_all_tabs` writes it from `SquadTabState::selected_name()`; the
/// poll task reads it, so the poller never touches UI state directly.
pub type SharedSelected = Arc<Mutex<Option<String>>>;

/// Dashboard selection, refreshed tasks, and viewer-owned refresh lifecycle.
pub struct SquadTabState {
    /// Index into `snapshot.tasks`. Clamped on read/move, never by the
    /// poller. Lives on the `Tab`, so it survives a tab switch.
    ///
    /// Kept as a single linear index rather than a `(row, col)` pair on
    /// purpose (WI 0106 Part 5): a linear index identifies the same *task*
    /// across a terminal resize regardless of how many grid columns that
    /// resize produces, so a reflow can never silently reselect a different
    /// card. `grid_columns` below is the only place column count feeds back
    /// into navigation.
    pub selected: usize,
    /// Column count the renderer last laid the card grid out with. Written
    /// by `render_squad_body` every frame from the actual `area.width`;
    /// read by `move_selection`/`move_selection_col` to turn a linear index
    /// into 2D up/down/left/right movement. Defaults to `1` (never
    /// rendered), which degrades navigation to the old single-column list
    /// behavior.
    pub grid_columns: usize,
    /// Shared snapshot published by the poll task.
    pub snapshot: SharedSquadSnapshot,
    /// True while the dashboard is active, so a visible live history graph
    /// can receive periodic updates between task-store revisions.
    pub focused: Arc<AtomicBool>,
    /// Cancels the poll task on tab close.
    pub cancel: CancellationToken,
    /// Handle to the poll task, aborted on `Drop`.
    poll_handle: Option<tokio::task::JoinHandle<()>>,
    /// Selected task name, published by `tick_all_tabs` and read by the
    /// poll task (see [`SharedSelected`]).
    pub poll_selected: SharedSelected,
    pub run_workflow_request: Arc<Mutex<Option<(String, crate::data::fs::task_store::RunId)>>>,
    pub poll_wake: Arc<tokio::sync::Notify>,
}

impl SquadTabState {
    pub fn new() -> Self {
        let cancel = CancellationToken::new();
        Self {
            selected: 0,
            grid_columns: 1,
            snapshot: Arc::new(Mutex::new(SquadSnapshot::default())),
            focused: Arc::new(AtomicBool::new(false)),
            cancel: cancel.clone(),
            poll_handle: None,
            poll_selected: Arc::new(Mutex::new(None)),
            run_workflow_request: Arc::new(Mutex::new(None)),
            poll_wake: Arc::new(tokio::sync::Notify::new()),
        }
    }

    /// Store the poll task handle so `Drop` can abort it.
    pub fn set_poll_handle(&mut self, handle: tokio::task::JoinHandle<()>) {
        self.stop_poll();
        self.poll_handle = Some(handle);
    }

    pub fn stop_poll(&mut self) {
        if let Some(handle) = self.poll_handle.take() {
            handle.abort();
            // A result already past its last await can still publish while
            // abort takes effect. Preserve the last task list, but give the
            // next connection its own presentation snapshot.
            let snapshot = self
                .snapshot
                .lock()
                .map(|value| value.clone())
                .unwrap_or_default();
            self.snapshot = Arc::new(Mutex::new(snapshot));
        }
    }

    /// Name of the currently selected task, if the list is non-empty.
    pub fn selected_name(&self) -> Option<String> {
        self.snapshot
            .lock()
            .ok()
            .and_then(|snap| snap.tasks.get(self.selected).map(|c| c.name.clone()))
    }

    /// Clone of the currently selected task, if the list is non-empty.
    pub fn selected_task(&self) -> Option<Task> {
        self.snapshot
            .lock()
            .ok()
            .and_then(|snap| snap.tasks.get(self.selected).cloned())
    }

    /// Number of tasks in the last-published snapshot.
    fn task_count(&self) -> usize {
        self.snapshot
            .lock()
            .ok()
            .map(|snap| snap.tasks.len())
            .unwrap_or(0)
    }

    /// Move the selection by `delta_rows` grid rows (Up/Down), using
    /// `grid_columns` to map the linear `selected` index to a row/column and
    /// back. With `grid_columns == 1` this degrades exactly to the old
    /// linear-list Up/Down behavior.
    ///
    /// Moving past the first/last row clamps rather than wraps. Moving down
    /// onto a ragged last row that doesn't have a card in the current column
    /// clamps to the last task instead of skipping a row or going out of
    /// bounds.
    pub fn move_selection(&mut self, delta_rows: isize) {
        let len = self.task_count();
        if len == 0 {
            self.selected = 0;
            return;
        }
        let columns = self.grid_columns.max(1);
        let rows_total = len.div_ceil(columns);
        let row = self.selected / columns;
        let col = self.selected % columns;
        let next_row =
            (row as isize + delta_rows).clamp(0, rows_total.saturating_sub(1) as isize) as usize;
        let candidate = next_row * columns + col;
        self.selected = candidate.min(len - 1);
    }

    /// Move the selection by `delta_cols` grid columns (Left/Right). Never
    /// crosses into an adjacent row — moving right off the end of a row (a
    /// ragged last row included) or left off its start just clamps in place.
    pub fn move_selection_col(&mut self, delta_cols: isize) {
        let len = self.task_count();
        if len == 0 {
            self.selected = 0;
            return;
        }
        let columns = self.grid_columns.max(1);
        let row = self.selected / columns;
        let col = self.selected % columns;
        let row_width = (len - row * columns).min(columns);
        let next_col =
            (col as isize + delta_cols).clamp(0, row_width.saturating_sub(1) as isize) as usize;
        self.selected = row * columns + next_col;
    }
}

impl Default for SquadTabState {
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for SquadTabState {
    fn drop(&mut self) {
        self.cancel.cancel();
        if let Some(handle) = self.poll_handle.take() {
            handle.abort();
        }
    }
}

impl SquadTabState {
    /// Freeze the task list with `reason` instead of blanking it: the
    /// daemon is gone, so the last known tasks stay on screen, marked stale.
    pub fn mark_unreachable(&self, reason: &str) {
        if let Ok(mut snapshot) = self.snapshot.lock() {
            snapshot.error = Some(reason.to_string());
            snapshot.list_failed = true;
            snapshot.loaded = true;
        }
    }

    /// The daemon answers again; the next poll replaces the stale state.
    pub fn mark_reachable(&self) {
        self.poll_wake.notify_one();
    }
}
