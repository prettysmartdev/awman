//! Pure presentation tables and buffer contracts through the production API.
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use awman::command::instance::feeds::AcpFeed;
use awman::data::config::agents::LaunchMode;
use awman::data::config::runtime::RuntimeKind;
use awman::data::launch_metadata::{LaunchFacts, LaunchId, LaunchMetadata, LaunchSubject};
use awman::data::program_status::{BlockedKind, EffectiveStatus, ProgramState};
use awman::data::session::{Session, SessionOpenOptions};
use awman::frontend::tui::frame_presenter::{
    FrameHints, FrameIndicators, FrameLayout, FrameStatus, LiveFrame,
};
use awman::frontend::tui::{acp_view, container_view, tabs};
use ratatui::backend::TestBackend;
use ratatui::buffer::Buffer;
use ratatui::prelude::*;
use ratatui::Terminal;
use unicode_width::UnicodeWidthStr;

use crate::support;

fn facts() -> LaunchFacts {
    LaunchFacts {
        subject: LaunchSubject::recorded_agent("my-reviewer", None),
        step: Some("verify".into()),
        ..Default::default()
    }
}

fn report(state: ProgramState) -> EffectiveStatus {
    EffectiveStatus {
        state,
        kind: None,
        progress: None,
        msg: None,
        app: None,
        id: None,
    }
}

fn row(buffer: &Buffer, y: u16) -> String {
    (buffer.area.x..buffer.area.right())
        .map(|x| buffer[(x, y)].symbol())
        .collect()
}

#[test]
fn runtime_and_transport_labels_are_independent_in_both_layouts() {
    let cases = [
        (Some(RuntimeKind::Docker), Some("containerized")),
        (Some(RuntimeKind::AppleContainers), Some("containerized")),
        (Some(RuntimeKind::DockerSbxExperimental), Some("sandboxed")),
        (Some(RuntimeKind::BuiltinExperimental), Some("microvm")),
        (None, None),
    ];
    for (runtime, label) in cases {
        for transport in [None, Some(LaunchMode::Stdio), Some(LaunchMode::Acp)] {
            let launch = LaunchFacts {
                runtime,
                transport,
                ..facts()
            };
            let presenter = LiveFrame::new(
                launch,
                FrameStatus::default(),
                FrameIndicators::default(),
                String::new(),
            );
            for layout in [FrameLayout::Maximized, FrameLayout::Minimized] {
                let (left, _) = presenter.titles(layout, 120);
                assert!(left.contains("my-reviewer"), "{left}");
                match label {
                    Some(label) => assert!(left.contains(&format!("({label})")), "{left}"),
                    None => assert!(!left.contains('('), "{left}"),
                }
                assert_eq!(left.contains("[ACP]"), transport == Some(LaunchMode::Acp));
                assert!(!left.contains("(acp)"));
            }
        }
    }
}

#[test]
fn agent_and_phase_titles_keep_their_distinct_subjects() {
    for (subject, expected, show_step) in [
        (
            LaunchSubject::recorded_agent("custom-reviewer", None),
            "custom-reviewer",
            true,
        ),
        (
            LaunchSubject::Phase {
                title: "install dependencies".into(),
            },
            "install dependencies",
            false,
        ),
        (LaunchSubject::Unknown, "agent", true),
    ] {
        let presenter = LiveFrame::new(
            LaunchFacts { subject, ..facts() },
            FrameStatus::default(),
            FrameIndicators::default(),
            String::new(),
        );
        for layout in [FrameLayout::Maximized, FrameLayout::Minimized] {
            let (title, _) = presenter.titles(layout, 120);
            assert!(title.contains(expected), "{title}");
            assert_eq!(title.contains("verify"), show_step, "{title}");
        }
    }
}

#[test]
fn effective_status_alone_colors_the_live_frame() {
    for (state, color) in [
        (None, Color::Green),
        (Some(ProgramState::Idle), Color::Green),
        (Some(ProgramState::Working), Color::Blue),
        (Some(ProgramState::Done), Color::Green),
        (Some(ProgramState::Blocked), Color::Yellow),
        (Some(ProgramState::Error), Color::Red),
    ] {
        let status = state.map(report);
        let presenter = LiveFrame::new(
            facts(),
            FrameStatus {
                report: status.as_ref(),
                ..Default::default()
            },
            FrameIndicators {
                stuck_warning: true,
                countdown_secs: Some(7),
            },
            String::new(),
        );
        assert_eq!(presenter.color(), color);
        let (title, details) = presenter.titles(FrameLayout::Minimized, 120);
        assert_eq!(title.contains('⚠'), state.is_none());
        assert!(details.contains("Yolo in 7s"));
    }
}

#[test]
fn status_fitting_handles_wide_text_tiny_widths_and_missing_stats() {
    let mut status = report(ProgramState::Blocked);
    status.kind = Some(BlockedKind::Permission);
    status.msg = Some("正在检查\n\u{202e} 工作流程".repeat(20));
    for stats in ["", " container-name | 1.5% | 128MiB | 00:42 "] {
        for state in [None, Some(&status)] {
            let presenter = LiveFrame::new(
                LaunchFacts {
                    subject: LaunchSubject::Phase {
                        title: "安装依赖🙂e\u{301}".repeat(20),
                    },
                    ..facts()
                },
                FrameStatus {
                    report: state,
                    ..Default::default()
                },
                FrameIndicators::default(),
                stats.into(),
            );
            for width in 0..=160 {
                for layout in [FrameLayout::Maximized, FrameLayout::Minimized] {
                    let (left, right) = presenter.titles(layout, width);
                    assert!(
                        left.width() + right.width() <= usize::from(width.saturating_sub(2)),
                        "width {width}: {left}{right}"
                    );
                    assert!(!left.contains('\n') && !left.contains('\u{202e}'));
                    if state.is_some() && width >= 28 {
                        assert!(left.contains("blocked: permission"), "{width}: {left}");
                    }
                }
            }
        }
    }
}

#[test]
fn rounded_frames_render_the_same_identity_runtime_status_and_color() {
    let mut status = report(ProgramState::Working);
    status.progress = Some(42);
    let presenter = LiveFrame::new(
        LaunchFacts {
            runtime: Some(RuntimeKind::BuiltinExperimental),
            transport: Some(LaunchMode::Acp),
            ..facts()
        },
        FrameStatus {
            report: Some(&status),
            silent_note: None,
        },
        FrameIndicators::default(),
        "cpu | memory | 00:42".into(),
    );
    let mut terminal = Terminal::new(TestBackend::new(100, 9)).unwrap();
    terminal
        .draw(|frame| {
            frame.render_widget(presenter.maximized_block(100), Rect::new(0, 0, 100, 5));
            presenter.render_minimized(Rect::new(0, 6, 100, 3), frame);
        })
        .unwrap();
    let buffer = terminal.backend().buffer();
    for y in [0, 7] {
        let text = row(buffer, y);
        for part in [
            "my-reviewer",
            "(microvm)",
            "[ACP]",
            "verify",
            "◐ 42% working",
            "cpu | memory | 00:42",
        ] {
            assert!(text.contains(part), "{text}");
        }
    }
    for (x, y, symbol) in [(0, 0, "╭"), (99, 4, "╯"), (0, 6, "╭"), (99, 8, "╯")] {
        assert_eq!(buffer[(x, y)].symbol(), symbol);
        assert_eq!(buffer[(x, y)].fg, Color::Blue);
    }
}

#[test]
fn scrollback_and_interaction_hints_cannot_overwrite_reported_status() {
    let status = report(ProgramState::Blocked);
    let presenter = LiveFrame::new(
        facts(),
        FrameStatus {
            report: Some(&status),
            ..Default::default()
        },
        FrameIndicators::default(),
        "long-container-name | CPU | memory | 00:42".into(),
    );
    for width in [24, 48, 100] {
        let mut terminal = Terminal::new(TestBackend::new(width, 5)).unwrap();
        terminal
            .draw(|frame| {
                frame.render_widget(
                    presenter.maximized_block_with_hints(
                        width,
                        FrameHints {
                            scrollback: Some("↑ scrollback (100 / 1000 lines)".into()),
                            interaction: Some("CTRL-Y to copy/yank text"),
                        },
                    ),
                    frame.area(),
                );
            })
            .unwrap();
        let buffer = terminal.backend().buffer();
        assert!(row(buffer, 0).contains("blocked"));
        assert!(!row(buffer, 0).contains("scrollback"));
        assert!(row(buffer, 4).contains("scrollback"));
        assert_eq!(buffer[(0, 0)].symbol(), "╭");
        assert_eq!(buffer[(width - 1, 0)].symbol(), "╮");
        assert_eq!(buffer[(0, 4)].symbol(), "╰");
        assert_eq!(buffer[(width - 1, 4)].symbol(), "╯");
    }
}

#[test]
fn empty_phase_windows_have_matching_rounded_frame_buffers() {
    let presenter = LiveFrame::new(
        LaunchFacts {
            subject: LaunchSubject::Phase {
                title: "setup".into(),
            },
            ..Default::default()
        },
        FrameStatus::default(),
        FrameIndicators::default(),
        String::new(),
    );
    let mut terminal = Terminal::new(TestBackend::new(40, 7)).unwrap();
    terminal
        .draw(|frame| {
            frame.render_widget(presenter.maximized_block(40), Rect::new(0, 0, 40, 3));
            presenter.render_minimized(Rect::new(0, 4, 40, 3), frame);
        })
        .unwrap();
    let title = " 🔒 setup ";
    let expected = Buffer::with_lines([
        format!("╭{title}{}╮", "─".repeat(38 - title.width())),
        format!("│{}│", " ".repeat(38)),
        format!("╰{}╯", "─".repeat(38)),
        " ".repeat(40),
        format!("╭{}╮", "─".repeat(38)),
        format!("│{title}{}│", " ".repeat(38 - title.width())),
        format!("╰{}╯", "─".repeat(38)),
    ]);
    let actual = terminal.backend().buffer();
    assert_eq!(actual.content.len(), expected.content.len());
    for (actual, expected) in actual.content.iter().zip(&expected.content) {
        assert_eq!(actual.symbol(), expected.symbol());
    }
    assert_eq!(actual[(0, 0)].fg, Color::Green);
    assert_eq!(actual[(0, 4)].fg, Color::Green);
}

#[test]
fn maximized_geometry_stays_inside_even_a_tiny_parent() {
    for width in 0..=30 {
        for height in 0..=30 {
            let outer = Rect::new(7, 9, width, height);
            for overview in [0, 5, u16::MAX] {
                let area = LiveFrame::maximized_area(outer, overview);
                assert!(area.x >= outer.x && area.right() <= outer.right());
                assert!(area.y >= outer.y && area.bottom() <= outer.bottom());
            }
        }
    }
}

#[tokio::test]
async fn stdio_and_acp_renderers_agree_on_reported_status_and_fallback() {
    let s = support::sandbox(
        "frontend::frame_presenter::stdio_and_acp_renderers_agree_on_reported_status_and_fallback",
    );
    let session = Session::open_at_directory_root(
        s.work(),
        SessionOpenOptions {
            env: Some(support::env_snapshot(&s)),
            ..Default::default()
        },
    )
    .unwrap();
    let mut tab = tabs::Tab::new_squad(session);
    for acp in [false, true] {
        for state in [
            None,
            Some(ProgramState::Working),
            Some(ProgramState::Blocked),
            Some(ProgramState::Error),
        ] {
            // The slot shows a launch exactly as Layer 2 published it; the
            // runtime label comes from that launch, never from the body kind.
            let (runtime, label) = if acp {
                (RuntimeKind::DockerSbxExperimental, "(sandboxed)")
            } else {
                (RuntimeKind::Docker, "(containerized)")
            };
            let mut launch_facts = facts().on_runtime(Some(runtime));
            if acp {
                launch_facts = launch_facts.via(LaunchMode::Acp);
            }
            let launch = LaunchMetadata::new(LaunchId::new(), launch_facts);
            let mut slot = if acp {
                tabs::ContainerSlot::new_acp(
                    "verify".into(),
                    launch,
                    Arc::new(Mutex::new(AcpFeed::default())),
                )
            } else {
                tabs::ContainerSlot::new("verify".into(), launch, 100)
            };
            slot.program_status = state.map(report);
            slot.stuck = true;
            slot.yolo_mode = true;
            tab.container_slots = vec![slot];
            let mut terminal = Terminal::new(TestBackend::new(120, 32)).unwrap();
            terminal
                .draw(|frame| {
                    if acp {
                        acp_view::render_acp_maximized(&mut tab, frame.area(), 0, frame);
                        acp_view::render_acp_bars(&tab, Rect::new(0, 29, 120, 3), frame, false);
                    } else {
                        container_view::render_container_maximized(
                            &mut tab,
                            frame.area(),
                            0,
                            frame,
                        );
                        container_view::render_container_bars(
                            &tab,
                            Rect::new(0, 29, 120, 3),
                            frame,
                            false,
                        );
                    }
                })
                .unwrap();
            let buffer = terminal.backend().buffer();
            let area = LiveFrame::maximized_area(Rect::new(0, 0, 120, 32), 0);
            for text in [row(buffer, area.y), row(buffer, 30)] {
                assert!(text.contains("my-reviewer"), "{text}");
                assert!(text.contains("verify"), "{text}");
                assert!(text.contains(label), "{text}");
                assert_eq!(text.contains("[ACP]"), acp);
                match state {
                    Some(state) => assert!(text.contains(state.as_str()), "{text}"),
                    None => assert!(text.contains('⚠'), "{text}"),
                }
            }
            let color = state.map(tabs::program_state_color).unwrap_or(Color::Green);
            assert_eq!(buffer[(area.x, area.y)].fg, color);
            assert_eq!(buffer[(0, 29)].fg, color);
        }
    }

    // Silence changes the note, never the state colour. Clearing a report
    // returns both frame sizes to green without inspecting terminal prose.
    let slot = &mut tab.container_slots[0];
    slot.program_status = Some(report(ProgramState::Working));
    slot.last_output_at = Instant::now() - Duration::from_secs(120);
    let mut terminal = Terminal::new(TestBackend::new(120, 32)).unwrap();
    terminal
        .draw(|frame| {
            acp_view::render_acp_maximized(&mut tab, frame.area(), 0, frame);
            acp_view::render_acp_bars(&tab, Rect::new(0, 29, 120, 3), frame, false);
        })
        .unwrap();
    let buffer = terminal.backend().buffer();
    let overlay = LiveFrame::maximized_area(Rect::new(0, 0, 120, 32), 0);
    assert!(row(buffer, overlay.y).contains("working · silent"));
    assert!(row(buffer, 30).contains("working · silent"));
    assert_eq!(buffer[(0, 29)].fg, Color::Blue);
    tab.container_slots[0].set_program_status(None);
    terminal
        .draw(|frame| acp_view::render_acp_bars(&tab, frame.area(), frame, false))
        .unwrap();
    assert_eq!(terminal.backend().buffer()[(0, 0)].fg, Color::Green);
    drop(tab);
    s.finish();
}
