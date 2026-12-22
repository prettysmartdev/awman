//! The Workflow Control Board and its two lighter siblings.
//!
//! Split out of `render/dialog.rs` by WI 0114 F-51: one `render_*` per
//! dialog variant, so the 1,700-line `match` in `render_dialog` is one call
//! per arm.

use super::super::*;
use crate::data::dialog::{WorkflowChoice as C, WorkflowChoiceOption};
use crate::frontend::tui::dialogs;
use crate::frontend::tui::viewer::ViewerMode;

/// Why an unavailable choice cannot be taken, with the TUI's key for what to
/// do about Restart: while peers of a parallel group still run, Ctrl-S
/// switches the focused container that Restart would act on. The engine's
/// reason names no key.
fn unavailable_reason(
    state: &dialogs::WorkflowControlBoardState,
    option: &WorkflowChoiceOption,
) -> Option<String> {
    let reason = option.unavailable_reason.as_deref()?;
    Some(
        if option.choice == C::RestartCurrent && state.parallel_peers_running > 0 {
            format!("{reason} Switch with Ctrl-S.")
        } else {
            reason.to_string()
        },
    )
}

/// The label of `choice`, or empty when the board does not show it.
fn label(state: &dialogs::WorkflowControlBoardState, choice: C) -> &str {
    state.option(choice).map_or("", |o| o.label.as_str())
}

pub(crate) fn render_control_board(
    state: &dialogs::WorkflowControlBoardState,
    area: Rect,
    frame: &mut Frame,
    mode: ViewerMode,
) {
    let reason_of = |choice: C| {
        state.option(choice).and_then(|option| {
            if mode == ViewerMode::ReadOnly {
                option.unavailable_reason.clone()
            } else {
                unavailable_reason(state, option)
            }
        })
    };
    let restart_reason = reason_of(C::RestartCurrent);
    let continue_reason = reason_of(C::ContinueCurrent);
    let back_reason = reason_of(C::CancelToPrevious);
    let finish = state.offers(C::FinishWorkflow);
    let retry_label = state
        .option(C::RetryFailedStep)
        .filter(|o| o.available)
        .map(|o| format!("  [{}] {}", C::RetryFailedStep.key(), o.label));
    let retry_w = retry_label
        .as_deref()
        .map(|s| unicode_width::UnicodeWidthStr::width(s) as u16 + 4)
        .unwrap_or(0);
    // Width fits the longest reason line (+ left margin) when present;
    // otherwise the diamond layout's natural minimum is comfortable.
    let max_reason_w = [&restart_reason, &continue_reason, &back_reason]
        .into_iter()
        .flatten()
        .map(|s| unicode_width::UnicodeWidthStr::width(s.as_str()) + 15)
        .max()
        .unwrap_or(0) as u16;
    let arrow_row_w = (unicode_width::UnicodeWidthStr::width(label(state, C::CancelToPrevious))
        + unicode_width::UnicodeWidthStr::width(label(state, C::LaunchNext))
        + 12) as u16;
    let max_failure_w = state
        .failure_lines
        .iter()
        .map(|s| unicode_width::UnicodeWidthStr::width(s.as_str()) + 6)
        .max()
        .unwrap_or(0) as u16;
    let status_w = state
        .status_line
        .as_deref()
        .map(|s| unicode_width::UnicodeWidthStr::width(s) as u16 + 6)
        .unwrap_or(0);
    let step_w = unicode_width::UnicodeWidthStr::width(state.step_name.as_str()) as u16 + 10;
    let width = max_reason_w
        .max(max_failure_w)
        .max(status_w)
        .max(step_w)
        .max(retry_w)
        .max(arrow_row_w)
        .max(56)
        .min(area.width.saturating_sub(4));
    let arrow_style = Style::default()
        .fg(Color::Cyan)
        .add_modifier(Modifier::BOLD);
    let label_style = Style::default().fg(Color::White);
    let dimmed_style = Style::default().fg(Color::DarkGray);
    let step_style = Style::default()
        .fg(Color::White)
        .add_modifier(Modifier::BOLD);
    // One arrow's glyph and label, styled by whether the board offers it.
    let arrow = |choice: C, glyph: &'static str| -> Vec<Span<'static>> {
        let (glyph_style, text_style) = if state.offers(choice) {
            (arrow_style, label_style)
        } else {
            (dimmed_style, dimmed_style)
        };
        vec![
            Span::styled(glyph, glyph_style),
            Span::styled(format!(" {}", label(state, choice)), text_style),
        ]
    };

    let mut lines: Vec<Line> = vec![Line::from(vec![
        Span::raw(if state.failed {
            " Failed step: "
        } else {
            " Step: "
        }),
        Span::styled(&state.step_name, step_style),
    ])];
    if let Some(status) = &state.status_line {
        lines.push(Line::from(Span::styled(
            format!("   {status}"),
            Style::default().fg(Color::Yellow),
        )));
    }
    if !state.failure_lines.is_empty() {
        let err_style = Style::default().fg(if state.failed {
            Color::Red
        } else {
            Color::Yellow
        });
        for line in &state.failure_lines {
            lines.push(Line::from(Span::styled(format!("   {line}"), err_style)));
        }
    }
    lines.push(Line::from(""));
    // ↑ Restart (top of diamond)
    let mut top = vec![Span::raw("         ")];
    top.extend(arrow(C::RestartCurrent, "\u{2191}"));
    lines.push(Line::from(top));
    if let Some(reason) = &restart_reason {
        lines.push(Line::from(Span::styled(
            format!("           {reason}"),
            dimmed_style,
        )));
    }
    lines.push(Line::from(""));
    // ← Back    → Next (middle of diamond)
    let mut middle = arrow(C::CancelToPrevious, "\u{2190}");
    middle.push(Span::raw("   "));
    middle.extend(arrow(C::LaunchNext, "\u{2192}"));
    lines.push(Line::from(middle));
    if let Some(reason) = &back_reason {
        lines.push(Line::from(Span::styled(
            format!("  {reason}"),
            dimmed_style,
        )));
    }
    lines.push(Line::from(""));
    // ↓ Next: same container (bottom of diamond)
    let mut bottom = vec![Span::raw("         ")];
    bottom.extend(arrow(C::ContinueCurrent, "\u{2193}"));
    lines.push(Line::from(bottom));
    if let Some(reason) = &continue_reason {
        lines.push(Line::from(Span::styled(
            format!("           {reason}"),
            dimmed_style,
        )));
    } else {
        lines.push(Line::from(""));
    }
    if let Some(retry) = retry_label {
        if continue_reason.is_some() {
            lines.push(Line::from(""));
        }
        lines.push(Line::from(Span::styled(
            retry,
            Style::default().fg(Color::Red),
        )));
    }
    if finish {
        lines.push(Line::from(""));
        let finish_style = Style::default()
            .fg(Color::Green)
            .add_modifier(Modifier::BOLD);
        lines.push(Line::from(vec![
            Span::raw("  "),
            Span::styled("[Enter]", finish_style),
            Span::styled(
                format!(" {}", label(state, C::FinishWorkflow)),
                finish_style,
            ),
        ]));
    }
    lines.push(Line::from(""));
    // The TUI's keys for Abort, Pause and Esc, with Layer 2's labels. Esc
    // pauses a board that cannot be dismissed, so Pause is listed once.
    let abort_key = if mode == ViewerMode::Attached {
        "[a]"
    } else {
        "[^C]"
    };
    let footer = if mode == ViewerMode::ReadOnly {
        "  Read-only view · workflow controls unavailable".to_string()
    } else if state.can_dismiss {
        format!(
            "  {abort_key} {}   [{}] {}   [Esc] {}",
            label(state, C::Abort),
            C::Pause.key(),
            label(state, C::Pause),
            state.dismiss_label
        )
    } else {
        format!(
            "  {abort_key} {}   [Esc] {}",
            label(state, C::Abort),
            state.dismiss_label
        )
    };
    lines.push(Line::from(Span::styled(footer, dimmed_style)));
    if mode != ViewerMode::Owner {
        lines.push(Line::from(Span::styled(
            "  [Ctrl-C or Ctrl-\\] Detach viewer",
            dimmed_style,
        )));
    }
    // The frame's borders and its padding row above and below the lines.
    let dialog_area = dialogs::centered_fixed(
        width,
        (lines.len() as u16 + 4).min(area.height.saturating_sub(2)),
        area,
    );
    let frame_colour = if state.failed {
        Color::Red
    } else {
        Color::Yellow
    };
    let inner = dialogs::render_dialog_frame(&state.title, frame_colour, dialog_area, frame);
    frame.render_widget(Paragraph::new(lines), inner);
}

pub(crate) fn render_yolo_countdown(
    state: &dialogs::WorkflowYoloCountdownState,
    area: Rect,
    frame: &mut Frame,
    mode: ViewerMode,
) {
    let emoji = if state.remaining_secs.is_multiple_of(2) {
        "\u{26a0}\u{fe0f}"
    } else {
        "\u{1f918}"
    };
    let fails = crate::frontend::program_status_text::countdown_fails_step(state.kind);
    let title = if fails {
        format!("{} Step fails in {}s", emoji, state.remaining_secs)
    } else {
        format!("{} Yolo in {}s", emoji, state.remaining_secs)
    };
    let step_w = unicode_width::UnicodeWidthStr::width(state.step_name.as_str()) as u16;
    let width = step_w
        .saturating_add(20)
        .max(56)
        .min(area.width.saturating_sub(4));
    let dialog_area = dialogs::centered_fixed(
        width,
        if mode == ViewerMode::Attached { 10 } else { 9 },
        area,
    );
    let inner = dialogs::render_dialog_frame(&title, Color::Magenta, dialog_area, frame);
    use crate::engine::workflow::actions::CountdownKind;
    let line = match state.kind {
        // The silence and retry countdowns keep their long-standing wording.
        CountdownKind::StuckStep | CountdownKind::FailureRetry => {
            format!("Auto-advancing in {}s", state.remaining_secs)
        }
        kind => crate::frontend::program_status_text::countdown_label(kind, state.remaining_secs),
    };
    let hint = if mode == ViewerMode::ReadOnly {
        "Read-only · [Ctrl-C] Detach viewer"
    } else if mode == ViewerMode::Attached {
        "[Esc] Cancel   [Ctrl-W] Control board\n  [Ctrl-C] Detach viewer"
    } else {
        "[Esc] Cancel   [Ctrl-W] Control board"
    };
    let text = format!("  Step: {}\n  {}\n\n  {hint}", state.step_name, line);
    frame.render_widget(Paragraph::new(text).wrap(Wrap { trim: false }), inner);
}

/// The close grace countdown, drawn like the yolo countdown: the run is
/// over and its tab closes when the engine's countdown reaches zero.
pub(crate) fn render_tab_closing(state: &dialogs::TabClosingState, area: Rect, frame: &mut Frame) {
    let title = format!("Closing in {}s", state.remaining_secs);
    let width = 56.min(area.width.saturating_sub(4));
    let dialog_area = dialogs::centered_fixed(width, 7, area);
    let inner = dialogs::render_dialog_frame(&title, Color::Magenta, dialog_area, frame);
    let text = format!(
        "  Run {}. This tab closes in {}s.\n\n  [Esc] Hide   [Ctrl-C] Close tab",
        state.outcome.to_lowercase(),
        state.remaining_secs
    );
    frame.render_widget(Paragraph::new(text).wrap(Wrap { trim: false }), inner);
}

pub(crate) fn render_step_confirm(
    state: &dialogs::WorkflowStepConfirmState,
    area: Rect,
    frame: &mut Frame,
    mode: ViewerMode,
) {
    let question = format!("  {}", state.question);
    let footer = if mode == ViewerMode::ReadOnly {
        "  Read-only · [Ctrl-C] Detach viewer".to_string()
    } else {
        format!(
            "  [Enter] {}   [Esc] {}   [Ctrl+W] {}",
            state.option(C::LaunchNext).map_or("", |o| o.label.as_str()),
            state.dismiss_label,
            state
                .option(C::OpenControlBoard)
                .map_or("", |o| o.label.as_str()),
        )
    };
    let body_w = unicode_width::UnicodeWidthStr::width(question.as_str())
        .max(unicode_width::UnicodeWidthStr::width(footer.as_str())) as u16
        + 4;
    let width = body_w.max(64).min(area.width.saturating_sub(4));
    let dialog_area = dialogs::centered_fixed(
        width,
        if mode == ViewerMode::Attached { 9 } else { 8 },
        area,
    );
    let inner = dialogs::render_dialog_frame(&state.title, Color::Green, dialog_area, frame);
    let mut lines = vec![
        Line::from(question),
        Line::from(""),
        Line::from(Span::styled(footer, Style::default().fg(Color::DarkGray))),
    ];
    if mode == ViewerMode::Attached {
        lines.push(Line::from(Span::styled(
            "  [Ctrl-C] Detach viewer",
            Style::default().fg(Color::DarkGray),
        )));
    }
    frame.render_widget(Paragraph::new(lines).wrap(Wrap { trim: false }), inner);
}

#[cfg(test)]
mod contracts {
    use super::*;
    use ratatui::{backend::TestBackend, Terminal};

    /// A board as Layer 2 sends it: the four arrows, Finish, Pause, Abort.
    fn board(failed: bool, running: bool, peers: usize) -> dialogs::WorkflowControlBoardState {
        let restart_reason =
            (peers > 0).then_some("Restart applies only to the focused container.");
        serde_json::from_value(serde_json::json!({
            "title": if failed { "Workflow Control — step failed" } else { "Workflow Control" },
            "step_name": "audit", "focused_step_name": "audit", "failed": failed,
            "choices": [
                {"choice": "launch_next", "label": "Next: new container", "available": true},
                {"choice": "continue_current", "label": "Next: same container", "available": false,
                 "unavailable_reason": "next step uses a different agent"},
                {"choice": "restart_current",
                 "label": if failed { "Restart failed step" } else { "Restart current step" },
                 "available": restart_reason.is_none(), "unavailable_reason": restart_reason},
                {"choice": "cancel_to_previous", "label": "Cancel to previous step", "available": true},
                {"choice": "finish_workflow", "label": "Finish workflow", "available": false},
                {"choice": "pause", "label": "Pause", "available": true},
                {"choice": "abort", "label": if failed { "Cancel workflow" } else { "Abort" }, "available": true}
            ],
            "can_dismiss": running, "dismiss_label": if running { "Dismiss" } else { "Pause" },
            "parallel_peer_count": if peers > 0 { peers + 1 } else { 0 },
            "parallel_peers_running": peers,
            "failure_lines": if failed { vec!["Exit code: 1"] } else { vec![] },
            "status_line": if running { Some("Agent is working") } else { None },
            "in_parallel_group": peers > 0
        }))
        .unwrap()
    }

    fn rendered(state: &dialogs::WorkflowControlBoardState) -> (String, Terminal<TestBackend>) {
        let mut terminal = Terminal::new(TestBackend::new(100, 32)).unwrap();
        terminal
            .draw(|frame| render_control_board(state, frame.area(), frame, ViewerMode::Owner))
            .unwrap();
        let text = terminal
            .backend()
            .buffer()
            .content
            .iter()
            .map(|cell| cell.symbol())
            .collect();
        (text, terminal)
    }

    /// Every word on the board is Layer 2's: the title, each label, the
    /// reasons and what Esc is called. The TUI adds only its keys.
    #[test]
    fn the_board_renders_layer_two_labels_with_the_tuis_keys() {
        for (failed, running) in [(true, false), (false, true)] {
            let state = board(failed, running, 0);
            let (text, terminal) = rendered(&state);
            assert_eq!(text.contains("step failed"), failed, "{text}");
            assert_eq!(text.contains("Restart failed step"), failed, "{text}");
            assert_eq!(text.contains("[^C] Cancel workflow"), failed, "{text}");
            assert!(text.contains("Cancel to previous step"), "{text}");
            assert!(text.contains("next step uses a different agent"), "{text}");
            let footer = if running {
                "[p] Pause   [Esc] Dismiss"
            } else {
                "[Esc] Pause"
            };
            let rows: Vec<String> = text
                .chars()
                .collect::<Vec<_>>()
                .chunks(100)
                .map(|row| row.iter().collect())
                .collect();
            assert!(text.contains(footer), "{}", rows.join("\n"));
            let detail = terminal
                .backend()
                .buffer()
                .content
                .iter()
                .find(|cell| cell.symbol() == if running { "A" } else { "E" })
                .unwrap();
            assert_eq!(detail.fg, if running { Color::Yellow } else { Color::Red });
        }
    }

    #[test]
    fn the_tui_adds_its_own_key_to_the_engines_restart_reason() {
        for peers in [1, 0] {
            let state = board(false, true, peers);
            let restart = state.option(C::RestartCurrent).unwrap();
            let expected = if peers > 0 {
                Some("Restart applies only to the focused container. Switch with Ctrl-S.")
            } else {
                None
            };
            assert_eq!(unavailable_reason(&state, restart).as_deref(), expected);
        }
    }

    #[test]
    fn the_step_confirm_renders_layer_two_words() {
        let state = crate::command::prompts::workflow_step_confirm("plan", "build");
        let mut terminal = Terminal::new(TestBackend::new(100, 20)).unwrap();
        terminal
            .draw(|frame| render_step_confirm(&state, frame.area(), frame, ViewerMode::Owner))
            .unwrap();
        let text: String = terminal
            .backend()
            .buffer()
            .content
            .iter()
            .map(|cell| cell.symbol())
            .collect();
        assert!(
            text.contains("Step 'plan' done. Advance to 'build'?"),
            "{text}"
        );
        assert!(text.contains("[Enter] Advance to 'build'"), "{text}");
        assert!(text.contains("[Esc] Pause"), "{text}");
        assert!(text.contains("[Ctrl+W] Workflow control board"), "{text}");
    }
}
