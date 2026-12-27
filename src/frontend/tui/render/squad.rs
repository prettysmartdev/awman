//! Squad dashboard body. Sibling of `command_box.rs` / `tab_bar.rs`.
//!
//! Renders the task grid plus the key-hint line. Reads only the dashboard's
//! shared snapshot (`App::active_dashboard`) — never the dashboard's synthetic
//! `Session`, never the persistent task store, never a gateway.

use super::*;

pub(super) mod task_editor;

use crate::data::fs::task_store::{RunPhase, RunStatus, Task, TaskStatus};
use crate::frontend::tui::squad_state::SquadSnapshot;

/// Minimum card size, in cells, per WI 0106 Part 5 ("generous size and
/// spacing"). The grid reflows its column count to keep every card at least
/// this wide as the tab is resized; card height is [`grid_card_height`].
const CARD_MIN_WIDTH: u16 = 30;
/// Two border rows plus the five body rows a card always carries: the
/// `Description` label, the description itself, and the `Last run` / `Outcome`
/// / `Next` pairs. The description gets a whole row of its own rather than
/// sharing one with its label, because on a minimum-width card an inline
/// `Description: ` would leave under half the row for the text it introduces.
const CARD_MIN_HEIGHT: u16 = 7;
/// The extra body row a card needs for WI 0116 §6b's `Env` line. Applied to
/// *every* card in the grid, but only when some task in the grid actually has
/// an unmet variable: cards must stay a uniform height (they are laid out on
/// shared rows), and a permanently taller card would cost every user a row of
/// vertical space to carry a flag almost none of them ever raise.
const CARD_ENV_ROW_HEIGHT: u16 = 1;
const CARD_COL_SPACING: u16 = 2;
const CARD_ROW_SPACING: u16 = 1;

/// The most columns the card grid ever lays out (WI 0110). This is what makes
/// a card at least a *third* of the grid width: `CARD_MIN_WIDTH` alone let a
/// wide terminal produce five or six columns of barely-readable cards, each
/// clipping its description to 30 cells. Fewer tasks still render fewer
/// columns — this is a ceiling, not a target.
const MAX_CARD_COLUMNS: usize = 3;

/// Render the squad task list into `area`.
pub(super) fn render_squad_body(app: &mut App, area: Rect, frame: &mut Frame) {
    let (snapshot, selected) = {
        match app.active_dashboard() {
            Some(state) => {
                let snap = state
                    .snapshot
                    .lock()
                    .ok()
                    .map(|g| g.clone())
                    .unwrap_or_default();
                (snap, state.selected)
            }
            None => (SquadSnapshot::default(), 0),
        }
    };

    let block = Block::default()
        .title(" squad ")
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(Style::default().fg(Color::Cyan));
    let inner = block.inner(area);
    frame.render_widget(block, area);
    if inner.height == 0 || inner.width == 0 {
        return;
    }

    // Optional header: the daemon-down state (kept above the last-known list,
    // never replacing it with an empty one), or the pre-first-poll loading
    // line.
    //
    // A *failed squad action* is deliberately not here: it is rendered in the
    // hint bar above the command box (`render/status_bar.rs`), the one row
    // that is on screen for every tab and already the place the TUI reports
    // what just happened. Keeping it out of the grid header stops the cards
    // from shifting down a row every time an action fails.
    let mut header_lines: Vec<Line> = Vec::new();
    if let Some(msg) = snapshot.error.as_ref() {
        header_lines.push(Line::from(Span::styled(
            crate::frontend::tui::squad_project::UNREACHABLE_TEXT,
            Style::default().fg(Color::Red).add_modifier(Modifier::BOLD),
        )));
        header_lines.push(Line::from(Span::styled(
            msg.clone(),
            Style::default().fg(Color::Red),
        )));
    } else if !snapshot.loaded {
        header_lines.push(Line::from(Span::styled(
            "Loading\u{2026}",
            Style::default().fg(Color::DarkGray),
        )));
    }
    let header_h = header_lines.len() as u16;

    let hint = "enter detail \u{b7} h history \u{b7} n new \u{b7} e edit \u{b7} \
                t trigger \u{b7} c cancel \u{b7} p pause \u{b7} r resume \u{b7} d delete";

    let chunks = Layout::vertical([
        Constraint::Length(header_h),
        Constraint::Min(1),
        Constraint::Length(1),
    ])
    .split(inner);

    if header_h > 0 {
        frame.render_widget(Paragraph::new(header_lines), chunks[0]);
    }

    let columns = render_task_grid(&snapshot.tasks, selected, chunks[1], frame);
    // Publish the column count the grid was actually laid out with so
    // Left/Right/Up/Down (`SquadTabState::move_selection`/`move_selection_col`)
    // can turn the linear `selected` index into 2D movement. Selection itself
    // stays a linear index into `tasks` (never a `(row, col)` pair), so a
    // reflow that changes `columns` can never silently reselect a different
    // task — see the field doc on `SquadTabState::grid_columns`.
    if let Some(state) = app.active_dashboard_mut() {
        state.grid_columns = columns;
    }

    frame.render_widget(
        Paragraph::new(Span::styled(hint, Style::default().fg(Color::DarkGray))),
        chunks[2],
    );
}

/// The column count a grid of `CARD_MIN_WIDTH`-plus-spacing cards fits into
/// `width`, capped at [`MAX_CARD_COLUMNS`]. Always at least 1, even when
/// `width` is narrower than one card — the single column just renders squeezed
/// rather than disappearing.
fn grid_columns_for_width(width: u16) -> usize {
    if width == 0 {
        return 1;
    }
    let cell = CARD_MIN_WIDTH + CARD_COL_SPACING;
    ((width / cell) as usize).clamp(1, MAX_CARD_COLUMNS)
}

/// Lay `tasks` out as a grid of rounded-rectangle cards and render it into
/// `area`. Returns the column count used, so the caller can publish it for
/// the key handler's 2D navigation. Renders an empty-state message instead
/// of a zero-card grid when `tasks` is empty.
fn render_task_grid(tasks: &[Task], selected: usize, area: Rect, frame: &mut Frame) -> usize {
    if tasks.is_empty() {
        render_empty_state(area, frame);
        return 1;
    }

    let columns = grid_columns_for_width(area.width);
    let card_height = grid_card_height(tasks);
    let row_cell = card_height + CARD_ROW_SPACING;
    let visible_rows = ((area.height / row_cell) as usize).max(1);
    let rows_total = tasks.len().div_ceil(columns);

    // When every row fits, show them all; otherwise scroll the row window so
    // the selected card is always on screen (selection is a linear index, so
    // this window never changes what task is selected — only what's drawn).
    let selected_row = selected / columns;
    let start_row = if rows_total <= visible_rows {
        0
    } else {
        selected_row
            .saturating_sub(visible_rows.saturating_sub(1))
            .min(rows_total - visible_rows)
    };
    let end_row = (start_row + visible_rows).min(rows_total);

    let row_constraints: Vec<Constraint> = (start_row..end_row)
        .map(|_| Constraint::Length(card_height))
        .collect();
    let row_areas = Layout::vertical(row_constraints)
        .spacing(CARD_ROW_SPACING)
        .split(area);

    // A card never spans more than half the grid width: with few columns the
    // remaining width is left empty rather than stretching one card across the
    // whole tab. On a terminal too narrow for a half-width card to reach the
    // minimum card width, the minimum wins and the card may exceed half.
    let card_width = grid_card_width(area.width, columns);

    for (ri, row_area) in row_areas.iter().enumerate() {
        let row = start_row + ri;
        let row_start = row * columns;
        let row_end = (row_start + columns).min(tasks.len());
        let n = row_end - row_start;
        if n == 0 {
            continue;
        }
        let col_constraints: Vec<Constraint> =
            (0..n).map(|_| Constraint::Length(card_width)).collect();
        // Flex::Start pins every card to its fixed width: leftover row width
        // stays empty instead of stretching the final card back to full width.
        let col_areas = Layout::horizontal(col_constraints)
            .flex(ratatui::layout::Flex::Start)
            .spacing(CARD_COL_SPACING)
            .split(*row_area);
        for (ci, card_area) in col_areas.iter().enumerate() {
            let idx = row_start + ci;
            render_task_card(&tasks[idx], idx == selected, *card_area, frame);
        }
    }

    columns
}

/// The height every card in the grid renders at: [`CARD_MIN_HEIGHT`], plus one
/// row when any task in `tasks` carries an unmet `env()` name.
///
/// Measured across the whole grid rather than per card because cards share
/// layout rows — a taller card in one column would leave a ragged row — and
/// because a card that grew only when affected would shift its neighbours
/// every time the daemon's coverage changed. With no unmet variable anywhere,
/// which is the common case, the grid is laid out exactly as it was before
/// WI 0116.
fn grid_card_height(tasks: &[Task]) -> u16 {
    if tasks.iter().any(|task| !task.unmet_env.is_empty()) {
        CARD_MIN_HEIGHT + CARD_ENV_ROW_HEIGHT
    } else {
        CARD_MIN_HEIGHT
    }
}

/// The width every card in the grid renders at: an even share of the grid
/// width, floored at a third of it (WI 0110) and capped at half of it (WI
/// 0108: a lone column must not produce a full-width card).
/// `CARD_MIN_WIDTH` still wins over the half-width cap so narrow terminals
/// keep a readable card.
///
/// The floor is what [`MAX_CARD_COLUMNS`] buys: with at most three columns the
/// even share is already at least a third, so the two agree by construction
/// rather than by coincidence — the floor is stated here so a future column
/// change cannot silently reintroduce sliver cards.
fn grid_card_width(area_width: u16, columns: usize) -> u16 {
    let columns = (columns.max(1)) as u16;
    let total_spacing = CARD_COL_SPACING * columns.saturating_sub(1);
    let usable = area_width.saturating_sub(total_spacing);
    let share = usable / columns;
    let floor = usable / MAX_CARD_COLUMNS as u16;
    let cap = (area_width / 2).max(CARD_MIN_WIDTH.min(area_width));
    share.min(cap).max(floor).max(1)
}

/// A message in place of the grid when there are no tasks — never a
/// zero-card layout with dangling borders.
fn render_empty_state(area: Rect, frame: &mut Frame) {
    if area.height == 0 || area.width == 0 {
        return;
    }
    let line_area = Rect {
        x: area.x,
        y: area.y + area.height / 2,
        width: area.width,
        height: 1,
    };
    frame.render_widget(
        Paragraph::new(Span::styled(
            "No squad tasks yet \u{2014} press 'n' to create one.",
            Style::default().fg(Color::DarkGray),
        ))
        .alignment(Alignment::Center),
        line_area,
    );
}

/// The outline colour shows task status independently of selection.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CardStatus {
    /// `TaskStatus::Paused`. The user switched it off; outranks everything.
    Paused,
    /// The most recent run is still going.
    Running,
    /// The most recent run is still going and is building a container image
    /// (WI 0105). Ranks exactly where [`Running`](Self::Running) does.
    Building,
    /// A `squad trigger` is waiting to be honoured on the next tick.
    Triggered,
    /// The most recent run ended `failed`.
    Failed,
    /// Has never run.
    NeverRun,
    /// Active, with an ordinary last outcome (or interrupted).
    Active,
}

impl CardStatus {
    pub(crate) fn color(self) -> Color {
        match self {
            Self::Paused => Color::DarkGray,
            Self::Running => Color::Blue,
            Self::Building => Color::Cyan,
            Self::Triggered => Color::Magenta,
            Self::Failed => Color::Red,
            Self::NeverRun => Color::Yellow,
            Self::Active => Color::Green,
        }
    }
}

/// The card colour for `task`, first match wins. Paused is a user decision
/// and outranks everything (the card should read "you switched this off"
/// even if its last run failed). A running task cannot honour a trigger
/// until it finishes, so running outranks triggered. Triggered outranks
/// failed because the user has just acted on the task and wants to see the
/// trigger acknowledged; the red returns if the triggered run fails too.
pub(crate) fn card_status(task: &Task) -> CardStatus {
    if task.status == TaskStatus::Paused {
        return CardStatus::Paused;
    }
    if task.last_run_status == Some(RunStatus::Running) {
        return match task.last_run_phase {
            Some(RunPhase::Building) => CardStatus::Building,
            None => CardStatus::Running,
        };
    }
    if task.trigger_requested_at.is_some() {
        return CardStatus::Triggered;
    }
    if task.last_run_status == Some(RunStatus::Failed) {
        return CardStatus::Failed;
    }
    if task.last_run_at.is_none() {
        return CardStatus::NeverRun;
    }
    CardStatus::Active
}

/// The thicker left edge occupies the same cell as the dashed edge.
const SELECTED_ROUNDED: ratatui::symbols::border::Set = ratatui::symbols::border::Set {
    vertical_left: ratatui::symbols::line::THICK_VERTICAL,
    ..ratatui::symbols::border::ROUNDED
};

/// Unselected cards have rounded corners with dashed edges.
pub(crate) const DASHED_ROUNDED: ratatui::symbols::border::Set = ratatui::symbols::border::Set {
    top_left: "\u{256d}",
    top_right: "\u{256e}",
    bottom_left: "\u{2570}",
    bottom_right: "\u{256f}",
    vertical_left: "\u{2506}",
    vertical_right: "\u{2506}",
    horizontal_top: "\u{254c}",
    horizontal_bottom: "\u{254c}",
};

/// Render a single task as a rounded-rectangle card: name as the block
/// title, then the same three fields the table used to show as columns
/// (summary, last run, next evaluation) as body lines.
///
/// Selection shades the body and adds a solid outline and the active tab's
/// `➡` title marker. The outline keeps its [`card_status`] colour.
fn render_task_card(task: &Task, is_selected: bool, area: Rect, frame: &mut Frame) {
    if area.width == 0 || area.height == 0 {
        return;
    }
    let color = card_status(task).color();
    let border_style = Style::default().fg(color);
    let (title_text, title_style) = if is_selected {
        (
            format!(" \u{27a1} {} ", task.name),
            Style::default().fg(color).add_modifier(Modifier::BOLD),
        )
    } else {
        (
            format!(" {} ", task.name),
            Style::default().add_modifier(Modifier::BOLD),
        )
    };
    let block = Block::default()
        .title(Span::styled(title_text, title_style))
        .borders(Borders::ALL)
        .border_style(border_style);
    let block = if is_selected {
        block.border_set(SELECTED_ROUNDED)
    } else {
        block.border_set(DASHED_ROUNDED)
    };
    let inner = block.inner(area);
    frame.render_widget(block, area);
    if inner.height == 0 || inner.width == 0 {
        return;
    }

    // Every value carries a grey label, so a card reads as a labelled record
    // rather than a stack of bare values whose meaning has to be inferred from
    // their order. The description used to be an unlabelled first line and the
    // last-run *timestamp* an unlabelled continuation of the outcome line;
    // both now say what they are. The description's label sits on its own row
    // so the text keeps the card's full width (the detail modal lays it out
    // the same way, for the same reason).
    //
    // No `.wrap()`: each `Line` is horizontally clipped to `inner.width` by
    // the buffer. Values are truncated explicitly (with an ellipsis) to the
    // width their label leaves, so the cut is visible rather than a silent
    // clip.
    let mut lines = task_build_lines(task, inner.width).unwrap_or_default();
    let building = !lines.is_empty();
    lines.extend([
        Line::from(Span::styled(
            "Description",
            Style::default().fg(Color::DarkGray),
        )),
        Line::from(Span::raw(
            crate::frontend::render_helpers::truncate_display(
                &first_line(&task.description),
                inner.width as usize,
            ),
        )),
    ]);
    if !building {
        let last_run = task
            .last_run_at
            .map(format_time)
            .unwrap_or_else(|| "—".into());
        lines.extend([
            labelled_card_line("Last run", &last_run, inner.width),
            labelled_card_line("Outcome", last_run_outcome(task), inner.width),
            labelled_card_line("Next", &next_evaluation(task), inner.width),
        ]);
    }
    // WI 0116 §6b: one more labelled row when the daemon has no value for one
    // of this task's `env()` names, and no row at all otherwise.
    //
    // Deliberately NOT a `CardStatus` variant. That precedence table answers
    // "what is this task's run state" and is documented and tested as such; an
    // unmet variable is orthogonal — a *paused* task can have one too — so
    // overloading the card colour would make two unrelated facts compete for
    // one channel. A labelled row states the fact without taking the colour.
    if !task.unmet_env.is_empty() {
        lines.push(labelled_card_line(
            "Env",
            &format!("\u{26a0} {} unmet", task.unmet_env.join(", ")),
            inner.width,
        ));
    }
    let mut body_style = Style::default();
    if is_selected {
        // Pair the charcoal fill with light text even on light terminals.
        // Lift only the grey labels so the build heading keeps its colour.
        body_style = body_style.fg(Color::Indexed(255)).bg(Color::Indexed(236));
        for span in lines.iter_mut().flat_map(|line| &mut line.spans) {
            if span.style.fg == Some(Color::DarkGray) {
                span.style.fg = Some(Color::Indexed(250));
            }
        }
    }
    frame.render_widget(Paragraph::new(lines).style(body_style), inner);
}

pub(super) fn task_build_lines(task: &Task, width: u16) -> Option<Vec<Line<'static>>> {
    (task.last_run_status == Some(RunStatus::Running)
        && task.last_run_phase == Some(RunPhase::Building))
    .then(|| build_lines(task.last_run_at, task.building_image.as_deref(), width))
}

/// Elapsed time is for the run, including any earlier images in its pool.
pub(super) fn build_heading(start: Option<awman_time::DateTime<awman_time::Utc>>) -> Line<'static> {
    let mut heading = "Building images".to_string();
    if let Some(start) = start {
        let secs = (awman_time::Utc::now() - start).num_seconds().max(0);
        heading.push_str(&format!(" · run {}:{:02}", secs / 60, secs % 60));
    }
    Line::styled(
        heading,
        Style::default()
            .fg(Color::Cyan)
            .add_modifier(Modifier::BOLD),
    )
}

pub(super) fn build_lines(
    start: Option<awman_time::DateTime<awman_time::Utc>>,
    image: Option<&str>,
    width: u16,
) -> Vec<Line<'static>> {
    let image = image.map(crate::frontend::render_helpers::terminal_safe_line);
    vec![
        build_heading(start),
        labelled_card_line("Image", image.as_deref().unwrap_or("preparing…"), width),
        Line::from("Tab opens when leader starts"),
    ]
}

/// One `label: value` card body line: the label in grey, the value in the
/// default foreground, truncated to whatever width the label leaves.
///
/// A card can be as narrow as [`CARD_MIN_WIDTH`], so the value is measured
/// against `width` minus the label rather than against the whole card — a
/// value truncated to the full card width would still overflow the border by
/// the length of its own label.
fn labelled_card_line<'a>(label: &str, value: &str, width: u16) -> Line<'a> {
    let label = format!("{label}: ");
    let value_width =
        (width as usize).saturating_sub(unicode_width::UnicodeWidthStr::width(label.as_str()));
    Line::from(vec![
        Span::styled(label, Style::default().fg(Color::DarkGray)),
        Span::raw(crate::frontend::render_helpers::truncate_display(
            value,
            value_width,
        )),
    ])
}

/// The outcome of the task's most recent run — what actually happened, not
/// whether the task is scheduled. Paused/active is separate state and is shown
/// separately; a task that has never run reads `never run`.
fn last_run_outcome(task: &Task) -> &'static str {
    match task.last_run_status {
        Some(status) => run_status_label(status, task.last_run_phase),
        None => "never run",
    }
}

/// What a run is shown as: its status, refined by its phase while it is still
/// running. A phase left beside a finished status is ignored, so a final
/// outcome is never hidden.
pub(crate) fn run_status_label(status: RunStatus, phase: Option<RunPhase>) -> &'static str {
    match status {
        RunStatus::Running => match phase {
            Some(RunPhase::Building) => "building",
            None => "running",
        },
        RunStatus::NotTriggered => "not triggered",
        RunStatus::WorkflowExecuted => "workflow executed",
        RunStatus::Failed => "failed",
        RunStatus::Interrupted => "interrupted",
        RunStatus::Canceled => "canceled",
    }
}

/// The first line of a (possibly multi-line) description, used as the
/// card's short summary.
fn first_line(description: &str) -> String {
    description.lines().next().unwrap_or("").to_string()
}

/// Format a timestamp for the card fields.
fn format_time(t: awman_time::DateTime<awman_time::Utc>) -> String {
    t.format("%Y-%m-%d %H:%M").to_string()
}

/// The task's next scheduled evaluation, as display text:
/// `paused` when paused, `now` when it has never run, otherwise
/// `last_run_at + interval`, or `backoff_until` when that is later.
fn next_evaluation(task: &Task) -> String {
    if task.status == TaskStatus::Paused {
        return "paused".to_string();
    }
    // A pending `t` outranks the schedule, so the card says so: the whole
    // point of triggering is to see that the task is no longer waiting for its
    // interval, and a card still showing "2026-09-03 04:00" would read as a
    // key that did nothing.
    if task.trigger_requested_at.is_some() {
        return "triggered \u{2014} next tick".to_string();
    }
    let Some(last) = task.last_run_at else {
        return "now".to_string();
    };
    let mut next = last + awman_time::Duration::seconds(task.interval_secs as i64);
    if let Some(backoff) = task.backoff_until {
        if backoff > next {
            next = backoff;
        }
    }
    format_time(next)
}

#[cfg(test)]
mod phase_tests;

/// The hint bar above the command box while the dashboard's grid is on
/// screen. The execution-window hints describe a window that is not there;
/// what is worth saying instead is the last dashboard action that failed:
/// every dashboard key dispatches through `spawn_command`, whose failure
/// lands in the tab's `ExecutionPhase` and in a status log the grid never
/// renders. A runtime notice (a close refusal, a daemon notice) wins.
pub(super) fn render_dashboard_hint_bar(app: &App, area: Rect, frame: &mut Frame) {
    use crate::frontend::tui::tabs::ExecutionPhase;
    let spans = if let Some(notice) = &app.status_bar.notice {
        vec![Span::styled(
            format!(" {notice} "),
            Style::default()
                .fg(Color::Yellow)
                .add_modifier(Modifier::BOLD),
        )]
    } else {
        match &app.active_tab().execution_phase {
            // Closing the task editor without saving is not a failure.
            ExecutionPhase::Error { command, message }
                if *message != crate::command::error::CommandError::Aborted.to_string() =>
            {
                vec![Span::styled(
                    format!(" {} ", squad_failure_text(command, message)),
                    Style::default().fg(Color::Red).add_modifier(Modifier::BOLD),
                )]
            }
            _ => vec![Span::styled(
                " \u{00b7} ctrl-t new task \u{00b7} ctrl-a/ctrl-d tabs ",
                Style::default().fg(Color::DarkGray),
            )],
        }
    };
    frame.render_widget(
        Paragraph::new(Line::from(spans)).style(Style::default().bg(Color::Black)),
        area,
    );
}

/// The hint-bar text for a dashboard action that failed. `command` is the
/// command line the key binding dispatched (`squad pause nightly`); it is
/// empty only when a failure arrives before one was recorded, which is why
/// the fallback still names squad rather than reading as a bare error.
pub(crate) fn squad_failure_text(command: &str, message: &str) -> String {
    if command.is_empty() {
        format!("squad action failed: {message}")
    } else {
        format!("{command} failed: {message}")
    }
}
/// The bottom-row squad indicator (WI 0112): `squad ●` with the word in grey
/// and the circle in the state colour, plus a one-cell right margin. Below
/// the full width only the circle (and margin) is drawn; below two cells,
/// nothing.
pub(super) fn indicator_spans(app: &App, available: u16) -> Vec<Span<'static>> {
    let state = app.squad.health();
    let colour = squad_indicator_color(state);
    let circle = Span::styled("\u{25cf}", Style::default().fg(colour));
    let margin = Span::raw(" ");
    // "squad " + "●" + " "
    const FULL_WIDTH: u16 = 8;
    if available >= FULL_WIDTH {
        vec![
            Span::styled("squad ", Style::default().fg(Color::DarkGray)),
            circle,
            margin,
        ]
    } else if available >= 2 {
        vec![circle, margin]
    } else {
        Vec::new()
    }
}

/// The indicator colour for each daemon-health state (WI 0112). `Unknown`
/// renders exactly like `NotRunning`.
///
/// `EnvUnmet` (WI 0116 §6c) shares `Unreachable`'s yellow, and that is a
/// decision rather than a collision: both mean "needs a look, not broken", they
/// cannot co-occur — an unreachable daemon cannot report coverage — and
/// `Unreachable` outranks `EnvUnmet` in `classify` anyway. An eighth colour to
/// separate two states that never appear together would cost more than it
/// explains.
pub(crate) fn squad_indicator_color(state: crate::engine::squad::SquadHealth) -> Color {
    use crate::engine::squad::SquadHealth as SquadIndicator;
    match state {
        SquadIndicator::Unknown | SquadIndicator::NotRunning => Color::DarkGray,
        SquadIndicator::Unreachable | SquadIndicator::EnvUnmet => Color::Yellow,
        SquadIndicator::Failed => Color::Red,
        SquadIndicator::Running => Color::Blue,
        SquadIndicator::Healthy => Color::Green,
    }
}
