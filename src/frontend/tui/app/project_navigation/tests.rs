//! Journeys through the real key handler, renderer and command-owned instance.
use super::*;
use crate::command::instance::{local::LocalInstanceBackend, InstanceParts};
use crate::data::config::env::EnvSnapshot;
use crate::data::project::{BindingMountScope, ProjectId, SetupSource};
use crate::data::session::{Session, SessionOpenOptions};
use crate::frontend::tui::{key_handler, render, tabs::ContainerWindowState};
use awman_test_support::{TestCase, TestSandbox};
use ratatui::{backend::TestBackend, Terminal};

fn fixture(s: &TestSandbox) -> (App, Arc<LocalInstanceBackend>) {
    // Match the binary's native Git containment setup before the backend
    // discovers repository roots. Without it Windows correctly refuses the
    // discovery probe, making a real Git root look like a plain directory.
    #[cfg(windows)]
    crate::engine::git::transport::install_windows_spawn(awman_host_shims::spawn_git);
    let env = EnvSnapshot::from_full_env(
        s.env()
            .iter()
            .map(|(k, v)| {
                (
                    k.to_string_lossy().into_owned(),
                    v.to_string_lossy().into_owned(),
                )
            })
            .collect(),
    );
    let session = Session::open_at_directory_root(
        s.work(),
        SessionOpenOptions {
            env: Some(env.clone()),
            ..Default::default()
        },
    )
    .unwrap();
    let backend = LocalInstanceBackend::open(InstanceParts {
        catalogue: CommandCatalogue::get(),
        engines: Engines::for_env(env.clone()).unwrap(),
        session_manager: Arc::new(SessionManager::in_memory(env.clone())),
        runtime: tokio::runtime::Handle::current(),
        env: Arc::new(move || env.clone()),
        presentation: Arc::new(TuiPresentation),
    });
    let app = App::with_backend(
        backend.clone(),
        Tab::new(session),
        tokio::runtime::Handle::current(),
    );
    (app, backend)
}
fn press(app: &mut App, code: KeyCode, modifiers: KeyModifiers) {
    key_handler::handle_key_event(app, KeyEvent::new(code, modifiers));
}
fn bare(app: &mut App, code: KeyCode) {
    press(app, code, KeyModifiers::NONE);
}
fn ctrl(app: &mut App, c: char) {
    press(app, KeyCode::Char(c), KeyModifiers::CONTROL);
}
fn draw(app: &mut App, width: u16, height: u16) -> String {
    let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
    terminal
        .draw(|frame| render::render_frame(app, frame))
        .unwrap();
    terminal
        .backend()
        .buffer()
        .content
        .iter()
        .map(|c| c.symbol())
        .collect()
}
fn draft(s: &TestSandbox, name: &str, setup: SetupSource) -> ProjectDraftWire {
    let root = s.work().join(name);
    std::fs::create_dir_all(&root).unwrap();
    ProjectDraftWire {
        name: name.into(),
        repos: vec![RepoDraftWire {
            slug: Some(name.to_ascii_lowercase()),
            source: RepoDraftSourceWire::Local { path: root },
            mount_scope: Some(BindingMountScope::Directory),
        }],
        primary: 0,
        setup_source: setup,
        default_agent: None,
    }
}
fn create(app: &mut App, d: ProjectDraftWire) -> ProjectId {
    match app
        .backend
        .project_request(ProjectRequest::Create { draft: d })
    {
        ProjectResult::Ok {
            response: ProjectResponse::Project { project, .. },
        } => {
            app.refresh_project_projection();
            project.id
        }
        other => panic!("create failed: {other:?}"),
    }
}
fn select(app: &mut App, id: Option<ProjectId>) {
    assert!(matches!(
        app.backend
            .project_request(ProjectRequest::Select { project_id: id }),
        ProjectResult::Ok { .. }
    ));
    app.refresh_project_projection();
}
fn named_tab(app: &mut App, backend: &LocalInstanceBackend, id: ProjectId) -> usize {
    let opened = backend
        .instance()
        .open_project_tab(
            OpenProjectTabRequest {
                project_id: id,
                primary: None,
                subdir: None,
                pty_size: (60, 20),
            },
            false,
        )
        .unwrap();
    let (tab, _) = Tab::from_opened(opened);
    app.tabs.push(tab);
    app.refresh_project_projection();
    app.tabs.len() - 1
}
fn settled(app: &mut App) {
    awman_test_support::wait_for(
        "project operation",
        std::time::Duration::from_secs(4),
        || {
            app.poll_project_operations();
            (!app.projects.busy()).then_some(())
        },
    );
}

#[cfg(unix)]
#[tokio::test]
async fn creation_tightens_existing_awman_home_before_approval() {
    use std::os::unix::fs::PermissionsExt;
    let s = crate::data::project::testing::sandbox(TestCase::component("frontend::tui::app::project_navigation::tests::creation_tightens_existing_awman_home_before_approval"));
    let (mut app, backend) = fixture(&s);
    std::fs::set_permissions(s.awman_home(), std::fs::Permissions::from_mode(0o755)).unwrap();
    let id = create(&mut app, draft(&s, "Payments", SetupSource::Project));
    assert_eq!(
        std::fs::metadata(s.awman_home())
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o700
    );
    assert!(app.projects.projection.entry(Some(id)).is_some());
    assert!(backend.projects().entry(Some(id)).is_some());
    drop(app);
    drop(backend);
    s.finish();
}

#[tokio::test]
async fn returning_to_a_selected_empty_project_opens_its_first_tab() {
    let s = crate::data::project::testing::sandbox(TestCase::component("frontend::tui::app::project_navigation::tests::returning_to_a_selected_empty_project_opens_its_first_tab"));
    let (mut first, backend) = fixture(&s);
    let id = create(&mut first, draft(&s, "Payments", SetupSource::Project));
    assert!(first.project_empty());
    drop(first);
    drop(backend);
    let (mut second, backend) = fixture(&s);
    assert_eq!(second.projects.projection.selected, Some(id));
    settled(&mut second);
    assert!(!second.project_empty());
    drop(second);
    drop(backend);
    s.finish();
}

#[tokio::test]
async fn an_empty_project_centres_its_name_and_the_keys_that_work_there() {
    let s = crate::data::project::testing::sandbox(TestCase::component("frontend::tui::app::project_navigation::tests::an_empty_project_centres_its_name_and_the_keys_that_work_there"));
    let (mut app, backend) = fixture(&s);
    create(&mut app, draft(&s, "Payments", SetupSource::Project));
    assert!(app.project_empty());
    let (width, height) = (100u16, 30u16);
    let screen = draw(&mut app, width, height);
    let rows: Vec<String> = screen
        .chars()
        .collect::<Vec<_>>()
        .chunks(width as usize)
        .map(|row| row.iter().collect())
        .collect();
    let row_of = |text: &str| {
        rows.iter()
            .position(|row| row.contains(text))
            .unwrap_or_else(|| panic!("{text:?} missing:\n{}", rows.join("\n")))
    };
    for hint in [
        "Open a new tab",
        "Switch or create a project",
        "Quit",
        "In a tab, try",
    ] {
        row_of(hint);
    }
    // Vertically centred: the "No tabs open" heading sits well below the top
    // border and the hints end well above the bottom one.
    let heading = row_of("No tabs open");
    let last = row_of("exec workflow");
    assert!(heading >= 5, "heading at row {heading}");
    assert!(last + 5 < height as usize, "hints end at row {last}");
    // Shortcut rows are padded to one width, so their keys line up.
    let open = &rows[row_of("Open a new tab")];
    let quit = &rows[row_of("Quit")];
    assert_eq!(open.find("Open a new tab"), quit.find("Quit"));
    drop(app);
    drop(backend);
    s.finish();
}

#[tokio::test]
async fn unavailable_project_can_be_closed_from_empty_view() {
    let s = crate::data::project::testing::sandbox(TestCase::component("frontend::tui::app::project_navigation::tests::unavailable_project_can_be_closed_from_empty_view"));
    let (mut app, backend) = fixture(&s);
    let id = create(&mut app, draft(&s, "Payments", SetupSource::Project));
    let project_dir = std::fs::read_dir(s.awman_home().join("projects"))
        .unwrap()
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .find(|path| path.join("config.json").exists())
        .unwrap();
    std::fs::remove_file(project_dir.join("config.json")).unwrap();
    backend.instance().refresh_projects();
    app.refresh_project_projection();
    assert!(draw(&mut app, 100, 30).contains("Close this project"));
    bare(&mut app, KeyCode::Enter);
    settled(&mut app);
    assert!(app.project_empty());
    bare(&mut app, KeyCode::Char('x'));
    settled(&mut app);
    assert_eq!(app.projects.projection.selected, None);
    assert!(app.projects.projection.entry(Some(id)).is_none());
    drop(app);
    drop(backend);
    s.finish();
}

#[tokio::test]
async fn default_layout_picker_and_wizard_cancel_are_compatible() {
    let s = crate::data::project::testing::sandbox(TestCase::component("frontend::tui::app::project_navigation::tests::default_layout_picker_and_wizard_cancel_are_compatible"));
    let (mut app, _) = fixture(&s);
    assert!(!app.projects.projection.sidebar_visible);
    assert_eq!(app.project_strip_width(80), 7);
    let original = draw(&mut app, 100, 30);
    ctrl(&mut app, 't');
    assert!(matches!(app.active_dialog, Some(Dialog::TextInput { .. })));
    bare(&mut app, KeyCode::Esc);
    ctrl(&mut app, 'p');
    bare(&mut app, KeyCode::Enter);
    assert_eq!(app.projects.wizard.as_ref().unwrap().page, Page::Name);
    assert!(draw(&mut app, 100, 30).contains("New project"));
    bare(&mut app, KeyCode::Esc);
    assert!(app.projects.wizard.is_none());
    assert_eq!(draw(&mut app, 100, 30), original);
    assert!(!app.backend.projects().sidebar_visible);
    drop(app);
    s.finish();
}

#[tokio::test]
async fn wizard_is_centered_and_uses_the_shared_dialog_frame() {
    let s = crate::data::project::testing::sandbox(TestCase::component("frontend::tui::app::project_navigation::tests::wizard_is_centered_and_uses_the_shared_dialog_frame"));
    let (mut app, backend) = fixture(&s);
    ctrl(&mut app, 'p');
    bare(&mut app, KeyCode::Enter);
    let mut terminal = Terminal::new(TestBackend::new(100, 30)).unwrap();
    terminal
        .draw(|frame| render::render_frame(&mut app, frame))
        .unwrap();
    let buffer = terminal.backend().buffer();
    // Inside the project strip and the tab frame.
    assert_eq!(buffer[(9, 5)].symbol(), "╭");
    assert!(buffer
        .content
        .iter()
        .map(|cell| cell.symbol())
        .collect::<String>()
        .contains("Step 1 of 7"));
    assert!(buffer
        .content
        .iter()
        .map(|cell| cell.symbol())
        .collect::<String>()
        .contains("Give this group of repositories"));
    drop(app);
    drop(backend);
    s.finish();
}

#[tokio::test]
async fn sidebar_highlight_cancel_confirm_and_plus_do_not_move_existing_tabs() {
    let s = crate::data::project::testing::sandbox(TestCase::component("frontend::tui::app::project_navigation::tests::sidebar_highlight_cancel_confirm_and_plus_do_not_move_existing_tabs"));
    let (mut app, _) = fixture(&s);
    let default_session = app.tabs[0].session_id;
    let id = create(&mut app, draft(&s, "Payments", SetupSource::PrimaryRepo));
    assert!(app.projects.projection.sidebar_visible);
    assert_eq!(
        app.projects
            .projection
            .project_of(&app.backend.tab_id(&default_session).unwrap()),
        Some(None)
    );
    select(&mut app, None);
    ctrl(&mut app, 'p');
    assert_eq!(app.projects.highlight, Some(0));
    bare(&mut app, KeyCode::Down);
    assert_eq!(app.projects.highlight, Some(1));
    assert_eq!(app.projects.projection.selected, None);
    assert!(draw(&mut app, 100, 30).contains("Payments"));
    assert!(app.project_strip_width(100) > 7);
    let mut terminal = Terminal::new(TestBackend::new(100, 30)).unwrap();
    terminal
        .draw(|frame| render::render_frame(&mut app, frame))
        .unwrap();
    assert_eq!(
        terminal.backend().buffer()[(0, 4)].fg,
        ratatui::style::Color::Cyan
    );
    assert_eq!(
        terminal.backend().buffer()[(1, 7)].fg,
        ratatui::style::Color::Yellow
    );
    assert_eq!(
        terminal.backend().buffer()[(1, 7)].bg,
        ratatui::style::Color::Reset
    );
    bare(&mut app, KeyCode::Esc);
    assert_eq!(app.projects.highlight, None);
    assert_eq!(app.project_strip_width(100), 7);
    let mut compact = Terminal::new(TestBackend::new(100, 30)).unwrap();
    compact
        .draw(|frame| render::render_frame(&mut app, frame))
        .unwrap();
    assert_eq!(compact.backend().buffer()[(3, 4)].symbol(), "D");
    let header: String = (1..6)
        .map(|x| compact.backend().buffer()[(x, 1)].symbol())
        .collect();
    assert_eq!(header, "awman");
    assert_eq!(compact.backend().buffer()[(0, 1)].symbol(), " ");
    assert_eq!(compact.backend().buffer()[(6, 1)].symbol(), " ");
    assert_eq!(
        compact.backend().buffer()[(1, 1)].fg,
        ratatui::style::Color::DarkGray
    );
    assert_eq!(compact.backend().buffer()[(3, 0)].symbol(), " ");
    assert_eq!(compact.backend().buffer()[(3, 2)].symbol(), " ");
    assert_eq!(app.projects.projection.selected, None);
    ctrl(&mut app, 'p');
    bare(&mut app, KeyCode::Down);
    bare(&mut app, KeyCode::Enter);
    settled(&mut app);
    settled(&mut app);
    assert_eq!(app.projects.projection.selected, Some(id));
    assert_eq!(app.projects.highlight, None);
    // Switching to a project never opens a tab for the user.
    assert!(app.project_empty());
    ctrl(&mut app, 'p');
    assert_eq!(app.projects.highlight, Some(1));
    bare(&mut app, KeyCode::Up);
    ctrl(&mut app, 'p');
    settled(&mut app);
    assert_eq!(app.projects.projection.selected, None);
    ctrl(&mut app, 'p');
    bare(&mut app, KeyCode::Down);
    bare(&mut app, KeyCode::Down);
    assert!(draw(&mut app, 100, 30).contains('+'));
    let mut expanded = Terminal::new(TestBackend::new(100, 30)).unwrap();
    expanded
        .draw(|frame| render::render_frame(&mut app, frame))
        .unwrap();
    let expanded_width = app.project_strip_width(100);
    assert_eq!(expanded_width % 2, 1);
    let wordmark_x = (expanded_width - 5) / 2;
    let expanded_header: String = (wordmark_x..wordmark_x + 5)
        .map(|x| expanded.backend().buffer()[(x, 1)].symbol())
        .collect();
    assert_eq!(expanded_header, "awman");
    assert_eq!(
        expanded.backend().buffer()[(wordmark_x - 1, 1)].symbol(),
        " "
    );
    assert_eq!(
        expanded.backend().buffer()[(wordmark_x + 5, 1)].symbol(),
        " "
    );
    assert_eq!(expanded.backend().buffer()[(0, 24)].symbol(), "╭");
    let plus_label: String = (1..15)
        .map(|x| expanded.backend().buffer()[(x, 25)].symbol())
        .collect();
    assert!(plus_label.contains("+ new project"));
    assert_eq!(
        expanded.backend().buffer()[(expanded_width - 2, 24)].symbol(),
        "╮"
    );
    bare(&mut app, KeyCode::Enter);
    assert!(app.projects.wizard.is_some());
    assert_eq!(app.tabs[0].session_id, default_session);
    drop(app);
    s.finish();
}

#[tokio::test]
async fn repeated_ctrl_p_wraps_projects_and_confirms_only_after_idle_delay() {
    let s = crate::data::project::testing::sandbox(TestCase::component("frontend::tui::app::project_navigation::tests::repeated_ctrl_p_wraps_projects_and_confirms_only_after_idle_delay"));
    let (mut app, _) = fixture(&s);
    create(&mut app, draft(&s, "Payments", SetupSource::PrimaryRepo));
    create(&mut app, draft(&s, "Accounts", SetupSource::PrimaryRepo));
    select(&mut app, None);
    ctrl(&mut app, 'p');
    let now = Instant::now();
    app.poll_project_selection(now + Duration::from_secs(10));
    assert_eq!(app.projects.highlight, Some(0));
    assert!(!app.projects.busy(), "opening alone never auto-selects");

    let key = KeyEvent::new(KeyCode::Char('p'), KeyModifiers::CONTROL);
    let start = now + Duration::from_secs(11);
    for (step, expected) in [1, 2, 0, 1].into_iter().enumerate() {
        let at = start + Duration::from_millis(step as u64 * 900);
        assert!(app.intercept_project_key_at(key, at));
        assert_eq!(app.projects.highlight, Some(expected));
        assert!(!app.projects.busy());
        assert_eq!(app.projects.projection.selected, None);
        app.poll_project_selection(at + Duration::from_millis(900));
        assert!(!app.projects.busy(), "each Ctrl-P restarts the delay");
    }
    assert!(draw(&mut app, 180, 30).contains("pause >1s"));
    let last = start + Duration::from_millis(2700);
    app.poll_project_selection(last + Duration::from_secs(1));
    assert!(!app.projects.busy(), "exactly one second is not enough");
    let expected = app.projects.projection.entries[1].id;
    app.poll_project_selection(last + Duration::from_millis(1001));
    assert!(app.projects.busy());
    settled(&mut app);
    assert_eq!(app.projects.projection.selected, expected);
    assert_eq!(app.projects.highlight, None);
    assert!(app.projects.wizard.is_none());
    assert_eq!(app.tabs.len(), 1, "switching does not create a tab");
    app.poll_project_selection(last + Duration::from_secs(5));
    assert!(!app.projects.busy());
    drop(app);
    s.finish();
}

#[tokio::test]
async fn intervening_keys_keep_ctrl_p_confirmation_manual() {
    let s = crate::data::project::testing::sandbox(TestCase::component("frontend::tui::app::project_navigation::tests::intervening_keys_keep_ctrl_p_confirmation_manual"));
    let (mut app, _) = fixture(&s);
    create(&mut app, draft(&s, "Payments", SetupSource::PrimaryRepo));
    for key in [
        KeyCode::Down,
        KeyCode::Up,
        KeyCode::Left,
        KeyCode::Char('z'),
    ] {
        select(&mut app, None);
        ctrl(&mut app, 'p');
        bare(&mut app, key);
        let highlight = app.projects.highlight.unwrap();
        let expected = app.projects.projection.entries[highlight].id;
        app.poll_project_selection(Instant::now() + Duration::from_secs(2));
        assert!(!app.projects.busy());
        ctrl(&mut app, 'p');
        assert!(app.projects.busy(), "Ctrl-P confirms after {key:?}");
        settled(&mut app);
        assert_eq!(app.projects.projection.selected, expected);
        assert_eq!(app.projects.highlight, None);
    }
    drop(app);
    s.finish();
}

#[tokio::test]
async fn cycling_yields_to_arrows_enter_and_escape_without_a_stale_timer() {
    let s = crate::data::project::testing::sandbox(TestCase::component("frontend::tui::app::project_navigation::tests::cycling_yields_to_arrows_enter_and_escape_without_a_stale_timer"));
    let (mut app, _) = fixture(&s);
    let id = create(&mut app, draft(&s, "Payments", SetupSource::PrimaryRepo));
    select(&mut app, None);
    ctrl(&mut app, 'p');
    ctrl(&mut app, 'p');
    bare(&mut app, KeyCode::Down);
    assert_eq!(app.projects.highlight, Some(2), "arrows can still reach +");
    app.poll_project_selection(Instant::now() + Duration::from_secs(2));
    assert!(!app.projects.busy());
    ctrl(&mut app, 'p');
    assert!(app.projects.wizard.is_none(), "only Enter opens +");
    assert_eq!(app.projects.highlight, Some(2));
    bare(&mut app, KeyCode::Enter);
    assert!(app.projects.wizard.is_some());
    bare(&mut app, KeyCode::Esc);

    ctrl(&mut app, 'p');
    ctrl(&mut app, 'p');
    bare(&mut app, KeyCode::Esc);
    app.poll_project_selection(Instant::now() + Duration::from_secs(2));
    assert_eq!(app.projects.projection.selected, None);
    assert!(!app.projects.busy());
    assert_eq!(app.projects.highlight, None);

    ctrl(&mut app, 'p');
    app.poll_project_selection(Instant::now() + Duration::from_secs(2));
    assert!(!app.projects.busy(), "reopening has no old deadline");
    ctrl(&mut app, 'p');
    bare(&mut app, KeyCode::Enter);
    assert!(
        app.projects.busy(),
        "Enter confirms immediately while cycling"
    );
    settled(&mut app);
    assert_eq!(app.projects.projection.selected, Some(id));
    assert_eq!(app.projects.highlight, None);
    drop(app);
    s.finish();
}

#[tokio::test]
async fn project_switch_restores_last_tab_and_tab_cycles_stay_grouped() {
    let s = crate::data::project::testing::sandbox(TestCase::component("frontend::tui::app::project_navigation::tests::project_switch_restores_last_tab_and_tab_cycles_stay_grouped"));
    let (mut app, backend) = fixture(&s);
    let id = create(&mut app, draft(&s, "Payments", SetupSource::PrimaryRepo));
    let first = named_tab(&mut app, &backend, id);
    let second = named_tab(&mut app, &backend, id);
    assert!(draw(&mut app, 100, 30).contains("Project: Payments | Repos: Payments"));
    app.active_tab = first;
    app.switch_to_next_tab();
    assert_eq!(app.active_tab, second);
    app.switch_to_next_tab();
    assert_eq!(app.active_tab, first);
    app.switch_to_prev_tab();
    assert_eq!(app.active_tab, second);
    select(&mut app, None);
    assert_eq!(app.active_tab, 0);
    app.switch_to_next_tab();
    assert_eq!(app.active_tab, 0);
    select(&mut app, Some(id));
    assert_eq!(app.active_tab, second);
    app.close_active_tab();
    assert!(!app.should_quit);
    app.close_active_tab();
    assert!(!app.should_quit);
    assert!(app.project_empty());
    assert!(app.projects.projection.entry(Some(id)).is_some());
    // Leaving the emptied project and coming back keeps it empty: switching
    // never opens a tab on the user's behalf.
    let before = app.tabs.len();
    ctrl(&mut app, 'p');
    assert_eq!(app.projects.highlight, Some(1));
    bare(&mut app, KeyCode::Up);
    ctrl(&mut app, 'p');
    settled(&mut app);
    assert_eq!(app.projects.projection.selected, None);
    ctrl(&mut app, 'p');
    bare(&mut app, KeyCode::Down);
    bare(&mut app, KeyCode::Enter);
    settled(&mut app);
    settled(&mut app);
    assert_eq!(app.projects.projection.selected, Some(id));
    assert!(app.project_empty());
    assert_eq!(app.tabs.len(), before);
    // Ctrl-T opens the project's tab straight away: no repository or
    // subdirectory picker, because every tab gets the same repositories.
    let before = app.tabs.len();
    ctrl(&mut app, 't');
    assert!(!app.projects.modal());
    settled(&mut app);
    assert_eq!(app.tabs.len(), before + 1);
    assert!(!app.project_empty());
    assert_eq!(app.projects.projection.selected, Some(id));
    drop(app);
    drop(backend);
    s.finish();
}

#[tokio::test]
async fn background_output_and_attention_tick_without_switching_projects() {
    let s = crate::data::project::testing::sandbox(TestCase::component("frontend::tui::app::project_navigation::tests::background_output_and_attention_tick_without_switching_projects"));
    let (mut app, backend) = fixture(&s);
    let id = create(&mut app, draft(&s, "Payments", SetupSource::PrimaryRepo));
    let index = named_tab(&mut app, &backend, id);
    app.tabs[index].start_container(
        crate::data::launch_metadata::LaunchMetadata::unknown(
            crate::data::launch_metadata::LaunchId::new(),
        ),
        "owned-test-slot".into(),
        40,
        10,
    );
    let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
    app.tabs[index].container_slots[0].container_stdout_rx = Some(rx.into());
    let session = app.tabs[index].session_id;
    app.pending_dialog_requests.insert(
        session,
        crate::data::dialog::DialogRequest::YesNo {
            title: "Approval".into(),
            body: "Continue?".into(),
        },
    );
    select(&mut app, None);
    tx.send(b"background progress\r\n".to_vec()).unwrap();
    app.tick_all_tabs();
    app.poll_dialog_requests();
    assert!(app.tabs[index].container_slots[0]
        .vt100_parser
        .screen()
        .contents()
        .contains("background progress"));
    assert!(app.active_dialog.is_none());
    assert_eq!(app.projects.projection.selected, None);
    assert_eq!(
        app.projects.projection.entry(Some(id)).unwrap().attention,
        1
    );
    assert!(draw(&mut app, 80, 24).contains('!'));
    select(&mut app, Some(id));
    app.poll_dialog_requests();
    assert!(matches!(app.active_dialog, Some(Dialog::YesNo { .. })));
    drop(app);
    drop(backend);
    s.finish();
}

#[tokio::test]
async fn shortcuts_precede_pty_and_modals_keep_project_keys() {
    let s = crate::data::project::testing::sandbox(TestCase::component("frontend::tui::app::project_navigation::tests::shortcuts_precede_pty_and_modals_keep_project_keys"));
    let (mut app, backend) = fixture(&s);
    create(&mut app, draft(&s, "Payments", SetupSource::PrimaryRepo));
    select(&mut app, None);
    app.tabs[0].start_container(
        crate::data::launch_metadata::LaunchMetadata::unknown(
            crate::data::launch_metadata::LaunchId::new(),
        ),
        "owned-test-slot".into(),
        40,
        10,
    );
    app.tabs[0].container_window_state = ContainerWindowState::Maximized;
    app.tabs[0].execution_phase = ExecutionPhase::Running {
        command: "chat".into(),
    };
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    app.tabs[0].container_slots[0].container_stdin_tx = Some(tx);
    bare(&mut app, KeyCode::Up);
    assert_eq!(rx.try_recv().unwrap(), b"\x1b[A");
    ctrl(&mut app, 'p');
    assert_eq!(app.projects.highlight, Some(0));
    assert!(rx.try_recv().is_err());
    app.tabs[0].last_overview_hlayout =
        Some(crate::frontend::tui::workflow_view::HorizontalLayout {
            first: 0,
            visible: 1,
            col_w: 20,
            hidden_left: 0,
            hidden_right: 2,
        });
    press(&mut app, KeyCode::Right, KeyModifiers::SHIFT);
    assert_eq!(app.tabs[0].workflow_overview_hscroll_offset, 1);
    assert_eq!(app.projects.highlight, Some(0));
    assert!(rx.try_recv().is_err());
    press(&mut app, KeyCode::Down, KeyModifiers::SHIFT);
    assert_eq!(app.projects.highlight, Some(0));
    bare(&mut app, KeyCode::Down);
    assert_eq!(app.projects.highlight, Some(1));
    assert!(rx.try_recv().is_err());
    bare(&mut app, KeyCode::Esc);
    assert_eq!(app.projects.projection.selected, None);
    app.active_dialog = Some(Dialog::YesNo {
        title: "Question".into(),
        body: "Keep focus".into(),
    });
    ctrl(&mut app, 'p');
    assert!(app.active_dialog.is_some());
    assert!(app.projects.highlight.is_none());
    assert!(rx.try_recv().is_err());
    app.active_dialog = None;
    press(&mut app, KeyCode::Up, KeyModifiers::SHIFT);
    assert!(rx.try_recv().is_ok());
    // Existing overview key mapping is exercised before the PTY path too.
    assert_eq!(
        crate::frontend::tui::keymap::map_key(
            KeyEvent::new(KeyCode::Left, KeyModifiers::SHIFT),
            crate::frontend::tui::keymap::FocusContext::ContainerMaximized,
            true
        ),
        crate::frontend::tui::keymap::Action::ScrollWorkflowOverviewLeft
    );
    drop(app);
    drop(backend);
    s.finish();
}

#[tokio::test]
async fn wizard_validation_create_cancel_and_errors_preserve_input() {
    let s = crate::data::project::testing::sandbox(TestCase::component("frontend::tui::app::project_navigation::tests::wizard_validation_create_cancel_and_errors_preserve_input"));
    let (mut app, _) = fixture(&s);
    ctrl(&mut app, 'p');
    bare(&mut app, KeyCode::Enter);
    let valid = draft(&s, "Payments", SetupSource::Project);
    {
        let wizard = app.projects.wizard.as_mut().unwrap();
        wizard.draft = valid.clone();
        wizard.page = Page::Setup;
    }
    bare(&mut app, KeyCode::Enter);
    bare(&mut app, KeyCode::Enter);
    settled(&mut app);
    let wizard = app.projects.wizard.as_ref().unwrap();
    assert!(wizard.validation.as_ref().unwrap().ok);
    assert!(wizard
        .lines()
        .iter()
        .any(|line| line.starts_with("Missing ")));
    let preview = draw(&mut app, 120, 40);
    assert!(preview.contains("Step 8 of 8"));
    assert!(preview.contains("REPOSITORIES"));
    assert!(!preview.contains("Some("));
    assert!(preview.contains("Setup origin"));
    assert!(preview.contains("Dockerfile refresh agent"));
    // Long sandbox paths can wrap the setup check several pages below.
    let mut review = preview;
    for _ in 0..20 {
        bare(&mut app, KeyCode::PageDown);
        review.push_str(&draw(&mut app, 120, 40));
        if review.contains("Missing") {
            break;
        }
    }
    assert!(review.contains("Missing"));
    bare(&mut app, KeyCode::Esc);
    assert!(!app.backend.projects().sidebar_visible);
    ctrl(&mut app, 'p');
    bare(&mut app, KeyCode::Enter);
    {
        let wizard = app.projects.wizard.as_mut().unwrap();
        wizard.draft = valid.clone();
        wizard.page = Page::Setup;
    }
    bare(&mut app, KeyCode::Enter);
    bare(&mut app, KeyCode::Enter);
    settled(&mut app);
    bare(&mut app, KeyCode::Enter);
    settled(&mut app);
    assert_eq!(app.projects.wizard.as_ref().unwrap().page, Page::Created);
    assert!(app.projects.wizard.as_ref().unwrap().offer_audit);
    assert!(app.projects.projection.selected.is_some());
    assert!(app.projects.wizard.as_ref().unwrap().first_tab_opened);
    assert!(!app.project_empty());
    bare(&mut app, KeyCode::Esc);
    ctrl(&mut app, 'p');
    bare(&mut app, KeyCode::Down);
    bare(&mut app, KeyCode::Enter);
    {
        let wizard = app.projects.wizard.as_mut().unwrap();
        wizard.draft = valid.clone();
        wizard.page = Page::Setup;
    }
    bare(&mut app, KeyCode::Enter);
    bare(&mut app, KeyCode::Enter);
    settled(&mut app);
    let wizard = app.projects.wizard.as_ref().unwrap();
    assert!(!wizard.validation.as_ref().unwrap().ok);
    assert_eq!(wizard.draft, valid);
    // A backend mutation failure uses the same modal rather than dropping input.
    app.project_operation(ProjectRequest::Create {
        draft: valid.clone(),
    });
    settled(&mut app);
    assert!(app
        .projects
        .wizard
        .as_ref()
        .unwrap()
        .error
        .as_ref()
        .unwrap()
        .contains("conflict"));
    assert_eq!(app.projects.wizard.as_ref().unwrap().draft, valid);
    drop(app);
    s.finish();
}

#[tokio::test]
async fn overflow_plus_and_small_terminal_frames_remain_usable() {
    let s = crate::data::project::testing::sandbox(TestCase::component("frontend::tui::app::project_navigation::tests::overflow_plus_and_small_terminal_frames_remain_usable"));
    let (mut app, _) = fixture(&s);
    // Real creation reveals the strip; extra presentation entries exercise overflow.
    create(&mut app, draft(&s, "Payments", SetupSource::PrimaryRepo));
    for i in 0..30 {
        let mut entry = app.projects.projection.entries[1].clone();
        entry.name = format!("Project {i}");
        entry.abbreviation = format!("{i}");
        app.projects.projection.entries.push(entry);
    }
    let count = app.projects.projection.entries.len();
    app.projects.highlight = Some(count);
    for (width, height) in [(80, 24), (20, 8), (8, 4), (4, 2), (2, 1), (1, 1)] {
        let screen = draw(&mut app, width, height);
        assert_eq!(screen.chars().count(), width as usize * height as usize);
        // Four rows hold the pinned Squad row before the plus.
        if width >= 4 && height > 4 {
            assert!(
                screen.contains('+'),
                "missing plus on {width}x{height}: {screen}"
            );
        }
        assert!(app.project_strip_width(width) < width);
    }
    bare(&mut app, KeyCode::Enter);
    assert!(app.projects.wizard.is_some());
    for (width, height) in [(20, 8), (8, 4), (4, 2), (2, 1), (1, 1)] {
        draw(&mut app, width, height);
    }
    bare(&mut app, KeyCode::Esc);
    select(&mut app, None);
    for (width, height) in [(20, 8), (8, 4), (4, 2), (2, 1), (1, 1)] {
        draw(&mut app, width, height);
    }
    drop(app);
    s.finish();
}

#[tokio::test]
async fn empty_project_never_forwards_keys_to_a_hidden_pty() {
    let s = crate::data::project::testing::sandbox(TestCase::component("frontend::tui::app::project_navigation::tests::empty_project_never_forwards_keys_to_a_hidden_pty"));
    let (mut app, _) = fixture(&s);
    let id = create(&mut app, draft(&s, "Payments", SetupSource::PrimaryRepo));
    app.tabs[0].start_container(
        crate::data::launch_metadata::LaunchMetadata::unknown(
            crate::data::launch_metadata::LaunchId::new(),
        ),
        "owned-test-slot".into(),
        40,
        10,
    );
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    app.tabs[0].container_slots[0].container_stdin_tx = Some(tx);
    app.tabs[0].container_window_state = ContainerWindowState::Maximized;
    app.tabs[0].execution_phase = ExecutionPhase::Running {
        command: "chat".into(),
    };
    bare(&mut app, KeyCode::Up);
    bare(&mut app, KeyCode::Char('x'));
    assert!(rx.try_recv().is_err());
    bare(&mut app, KeyCode::Enter);
    settled(&mut app);
    assert_eq!(app.projects.projection.selected, Some(id));
    assert!(!app.project_empty());
    assert!(rx.try_recv().is_err());
    drop(app);
    s.finish();
}

mod editor;

#[tokio::test]
async fn squad_sidebar_placement_and_selection() {
    let s = crate::data::project::testing::sandbox(TestCase::component(
        "frontend::tui::app::project_navigation::tests::squad_sidebar_placement_and_selection",
    ));
    let (mut app, _) = fixture(&s);
    let previous = app.active_tab().session_id;
    let mut terminal = Terminal::new(TestBackend::new(100, 30)).unwrap();
    terminal
        .draw(|f| render::render_frame(&mut app, f))
        .unwrap();
    assert_eq!(terminal.backend().buffer()[(3, 28)].symbol(), "S");
    ctrl(&mut app, 'p');
    let expanded = draw(&mut app, 100, 30);
    assert!(expanded.find("+ new project").unwrap() < expanded.rfind("squad").unwrap());
    assert_eq!(app.projects.highlight, Some(1));
    bare(&mut app, KeyCode::Down);
    assert_eq!(app.projects.highlight, Some(2));
    ctrl(&mut app, 'e');
    ctrl(&mut app, 'd');
    assert!(app.projects.editor.is_none() && app.projects.delete.is_none());
    assert_eq!(app.projects.highlight, Some(2));
    bare(&mut app, KeyCode::Enter);
    assert!(app.projects.squad_selected);
    assert!(app.projects.highlight.is_none());
    // No daemon runs here: selecting Squad offers to start it, and
    // declining returns to the previous project.
    assert!(
        matches!(app.active_dialog, Some(Dialog::SquadStartConfirm { .. })),
        "{:?}",
        app.active_dialog.as_ref().map(std::mem::discriminant)
    );
    bare(&mut app, KeyCode::Char('n'));
    assert!(app.active_dialog.is_none());
    assert!(!app.squad_selected());
    assert_eq!(app.active_tab().session_id, previous);
    app.select_squad_project();
    assert!(matches!(
        app.active_dialog,
        Some(Dialog::SquadStartConfirm { .. })
    ));
    bare(&mut app, KeyCode::Esc);
    assert!(!app.squad_selected());
    assert_eq!(app.active_tab().session_id, previous);
    ctrl(&mut app, 'p');
    ctrl(&mut app, 'p');
    assert_eq!(app.projects.highlight, Some(0));
    bare(&mut app, KeyCode::Esc);
    create(&mut app, draft(&s, "Payments", SetupSource::PrimaryRepo));
    app.projects.squad_selected = false;
    ctrl(&mut app, 'p');
    let expanded = draw(&mut app, 100, 30);
    assert!(expanded.find("Payments").unwrap() < expanded.find("+ new project").unwrap());
    assert!(expanded.find("+ new project").unwrap() < expanded.rfind("squad").unwrap());
    bare(&mut app, KeyCode::Esc);
    drop(app);
    s.finish();
}
