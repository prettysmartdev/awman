//! Presentation of a live launch frame, for stdio and ACP launches alike.
//!
//! Launch facts and effective status arrive from their owners. This module only
//! formats them; it neither resolves identities nor interprets terminal output.

use ratatui::prelude::*;
use ratatui::widgets::{Block, BorderType, Borders, Paragraph};
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

use crate::data::launch_metadata::{LaunchFacts, LaunchSubject};
use crate::data::program_status::EffectiveStatus;
use crate::frontend::program_status_text::{display_msg, short_label, tab_glyph};
use crate::frontend::tui::tabs::program_state_color;

/// Status wording already selected by the slot's existing silence policy.
#[derive(Default)]
pub struct FrameStatus<'a> {
    pub report: Option<&'a EffectiveStatus>,
    pub silent_note: Option<String>,
}

/// Attention indicators do not override the reported status colour.
#[derive(Default)]
pub struct FrameIndicators {
    pub stuck_warning: bool,
    pub countdown_secs: Option<u64>,
}

/// Navigation and interaction hints share a fitted footer, leaving the
/// reported status readable on the top border even while scrolling.
#[derive(Default)]
pub struct FrameHints {
    pub scrollback: Option<String>,
    pub interaction: Option<&'static str>,
}

/// What a frame calls the thing running in it: the agent's configured name or
/// the phase step's title, and a neutral placeholder while the launch's
/// subject is unknown (never a guessed agent).
pub fn subject_label(subject: &LaunchSubject) -> &str {
    subject.label().unwrap_or("agent")
}

#[derive(Clone, Copy)]
pub enum FrameLayout {
    Maximized,
    Minimized,
}

/// One formatting policy for every live frame, independent of its body.
pub struct LiveFrame<'a> {
    launch: LaunchFacts,
    status: FrameStatus<'a>,
    indicators: FrameIndicators,
    stats: String,
}

impl<'a> LiveFrame<'a> {
    pub const BAR_HEIGHT: u16 = 3;

    pub fn new(
        launch: LaunchFacts,
        status: FrameStatus<'a>,
        indicators: FrameIndicators,
        stats: String,
    ) -> Self {
        Self {
            launch,
            status,
            indicators,
            stats,
        }
    }

    /// Center within the execution area, clamping even on tiny terminals.
    pub fn maximized_area(outer: Rect, overview_height: u16) -> Rect {
        let top = 3.min(outer.height);
        let height = outer
            .height
            .saturating_sub(top.saturating_add(5).saturating_add(overview_height));
        let width = ((u32::from(outer.width) * 95 / 100) as u16)
            .max(10)
            .min(outer.width);
        let window_height = ((u32::from(height) * 95 / 100) as u16).max(5).min(height);
        Rect::new(
            outer.x + outer.width.saturating_sub(width) / 2,
            outer.y + top + height.saturating_sub(window_height) / 2,
            width,
            window_height,
        )
    }

    pub fn color(&self) -> Color {
        self.status
            .report
            .map(|report| program_state_color(report.state))
            .unwrap_or(Color::Green)
    }

    /// Rounded live-frame construction, also used by the minimized paragraph.
    pub fn block(&self) -> Block<'static> {
        Block::default()
            .borders(Borders::ALL)
            .border_type(BorderType::Rounded)
            .border_style(Style::default().fg(self.color()))
    }

    pub fn maximized_block(&self, width: u16) -> Block<'static> {
        let (left, right) = self.titles(FrameLayout::Maximized, width);
        self.block()
            .title(Line::from(left).alignment(Alignment::Left))
            .title(Line::from(right).alignment(Alignment::Right))
    }

    pub fn maximized_block_with_hints(&self, width: u16, hints: FrameHints) -> Block<'static> {
        let mut block = self.maximized_block(width);
        let parts: Vec<&str> = hints
            .scrollback
            .as_deref()
            .into_iter()
            .chain(hints.interaction)
            .collect();
        if !parts.is_empty() {
            let footer = fit_prefix(
                &format!(" {} ", parts.join(" | ")),
                usize::from(width.saturating_sub(2)),
            );
            block = block.title_bottom(
                Line::from(Span::styled(footer, Style::default().fg(Color::Yellow)))
                    .alignment(Alignment::Center),
            );
        }
        block
    }

    pub fn render_minimized(&self, area: Rect, frame: &mut Frame) {
        let (left, right) = self.titles(FrameLayout::Minimized, area.width);
        frame.render_widget(
            Paragraph::new(Line::from(format!("{left}{right}")))
                .style(Style::default().fg(self.color()))
                .block(self.block()),
            area,
        );
    }

    pub fn titles(&self, layout: FrameLayout, width: u16) -> (String, String) {
        let label = subject_label(&self.launch.subject);
        let mut left = String::from(" ");
        if self.indicators.stuck_warning && self.status.report.is_none() {
            left.push_str("⚠ ");
        }
        left.push_str(&format!("🔒 {label}"));
        if let Some(isolation) = self.launch.isolation() {
            left.push_str(&format!(" ({isolation})"));
        }
        if self.launch.is_acp() {
            left.push_str(" [ACP]");
        }
        if !matches!(self.launch.subject, LaunchSubject::Phase { .. }) {
            if let Some(step) = self.launch.step.as_deref().filter(|step| !step.is_empty()) {
                match layout {
                    FrameLayout::Maximized => left.push_str(&format!(" — {step}")),
                    FrameLayout::Minimized => left.push_str(&format!(" [{step}]")),
                }
            }
        }
        left.push(' ');

        let mut details = Vec::new();
        if let Some(seconds) = self.indicators.countdown_secs {
            details.push(format!("Yolo in {seconds}s"));
        }
        if !self.stats.trim().is_empty() {
            details.push(self.stats.trim().to_owned());
        }
        let right = if details.is_empty() {
            String::new()
        } else {
            let prefix = match layout {
                FrameLayout::Maximized => " ",
                FrameLayout::Minimized => "| ",
            };
            format!("{prefix}{} ", details.join(" | "))
        };
        self.fit_titles(left, right, width)
    }

    /// Fit a frame's titles to its width; the reported status keeps priority.
    fn fit_titles(&self, left: String, right: String, width: u16) -> (String, String) {
        let room = usize::from(width.saturating_sub(2));
        let Some(head) = self.status_text(0) else {
            let left = fit_suffix(&left, room);
            let right = if left.width() + right.width() <= room {
                right
            } else {
                String::new()
            };
            return (left, right);
        };

        // Status takes priority over names and statistics. With fewer cells
        // than the state itself, spend every available cell on the state.
        let min_status_width = head.width() + 3; // `— ` and trailing space
        if room <= min_status_width {
            return (fit_prefix(&head, room), String::new());
        }
        let left = fit_suffix(&left, room.saturating_sub(min_status_width));
        let right = if left.width() + min_status_width + right.width() <= room {
            right
        } else {
            String::new()
        };
        let budget = room.saturating_sub(left.width() + right.width() + 3);
        let status = self.status_text(budget).unwrap_or(head);
        (format!("{left}— {} ", fit_prefix(&status, budget)), right)
    }

    fn status_text(&self, cells: usize) -> Option<String> {
        let report = self.status.report?;
        let head = self.status.silent_note.clone().unwrap_or_else(|| {
            let glyph = tab_glyph(report);
            if glyph.is_empty() {
                short_label(report)
            } else {
                format!("{glyph} {}", short_label(report))
            }
        });
        let msg_room = cells.saturating_sub(head.width() + 3);
        if msg_room < 8 {
            return Some(head);
        }
        match report.msg.as_deref().map(|msg| display_msg(msg, msg_room)) {
            Some(msg) if !msg.is_empty() => Some(format!("{head} — {msg}")),
            _ => Some(head),
        }
    }
}

fn fit_prefix(text: &str, cells: usize) -> String {
    if text.width() <= cells {
        return text.to_owned();
    }
    if cells == 0 {
        return String::new();
    }
    let mut used = 0;
    let prefix: String = text
        .chars()
        .take_while(|c| {
            used += c.width().unwrap_or(0);
            used < cells
        })
        .collect();
    format!("{prefix}…")
}

fn fit_suffix(text: &str, cells: usize) -> String {
    if text.width() <= cells {
        return text.to_owned();
    }
    if cells < 3 {
        return fit_prefix(text, cells);
    }
    let mut used = 0;
    let suffix: String = text
        .chars()
        .rev()
        .take_while(|c| {
            used += c.width().unwrap_or(0);
            used <= cells - 2
        })
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .collect();
    format!(" …{suffix}")
}
