//! The ordinary daemon-backed TUI submission and a scheduled evaluation
//! actually run the same generated graph. Observe their owner protocol at
//! the leader, sequential step, parallel group, and completion boundaries.
use super::*;
use awman::command::{
    commands::squad::evaluation::{LocalTaskEvaluator, SquadRunFrontends, SquadRunStart},
    dispatch::{catalogue::CommandCatalogue, CommandOutcome},
    error::CommandError,
    instance::{
        frontend::InstanceCommandFrontend,
        host::{
            EngineInstanceHost, FrontendSession, HostParts, InstanceOpener, OpenInstanceRequest,
            OpenedInstance,
        },
        squad_tab_set::SquadTabSet,
        EngineInstance, HostedOptions, InitialTabSpec, InstanceParts,
    },
    integrations::IntegrationRegistry,
};
use awman::data::{
    config::env::EnvSnapshot,
    dialog::{DialogRequest, DialogResponse, WorkflowChoice, WorkflowControlBoardState},
    frontend_protocol::*,
    fs::{MountScope, RunStatus, SquadPaths, Task, TaskStatus, TaskStore},
    ids::{InstanceId, RunId, TaskId},
    instance_snapshot::{
        ExecutionPhase, InstanceDelta, InstanceSnapshot, RunEndWire, SlotPlacement, TabSnapshot,
    },
    session_manager::SessionManager,
};
use awman::engine::{
    squad::SquadScheduler,
    terminal_hub::{TerminalHub, TerminalHubConfig},
};
use awman::frontend::tui::{
    command_frontend::TuiPresentation,
    frame_presenter::{FrameIndicators, FrameLayout, FrameStatus, LiveFrame},
};
use awman_test_support::{fakes::FakeCli, wait_for_async_with};
use std::time::{Duration, Instant};

pub(super) const WORKFLOW: &str = r#"
title = "Presentation parity"
agent = "claude"
[[steps]]
name = "first"
prompt = "First"
[[steps]]
name = "left"
prompt = "Left"
depends_on = ["first"]
[[steps]]
name = "right"
prompt = "Right"
depends_on = ["first"]
"#;

const SIZE: TermSize = TermSize {
    cols: 120,
    rows: 40,
};
const WAIT: Duration = Duration::from_secs(8);

/// Only runtime and initial workspace are substituted. Submit, command
/// construction, frontend, host relay and dialog handling remain production.
struct Opener {
    engines: Engines,
    session: Session,
}
impl InstanceOpener for Opener {
    fn open(&self, request: OpenInstanceRequest) -> Result<OpenedInstance, CommandError> {
        let env = self.session.env().clone();
        let instance = EngineInstance::new_hosted(
            InstanceParts {
                catalogue: request.catalogue,
                engines: self.engines.clone(),
                session_manager: Arc::new(SessionManager::in_memory(env.clone())),
                runtime: tokio::runtime::Handle::current(),
                env: Arc::new(move || env.clone()),
                presentation: Arc::new(TuiPresentation),
            },
            HostedOptions {
                id: request.id,
                kind: awman::command::dispatch::catalogue::FrontendKind::RELAYED_TUI,
                hub: Some(request.hub),
                executor: request.executor,
            },
        );
        instance.set_input_available(true);
        Ok(OpenedInstance {
            instance,
            initial: InitialTabSpec::Session {
                session: self.session.clone(),
                // Start with an empty normal tab to avoid a concurrent ready.
                fatal_startup_error: true,
                pty_size: (SIZE.cols, SIZE.rows),
            },
            notices: vec![],
        })
    }
}

/// Check the type erasure at actual scheduler admission. The ordinary
/// Submit path constructs the same concrete PreparedRun.frontend field
/// (also enforced by the architecture gate).
struct CheckedFrontends(Arc<SquadTabSet>);
impl SquadRunFrontends for CheckedFrontends {
    fn run_frontend(
        &self,
        run: &SquadRunStart,
    ) -> Result<
        Box<dyn awman::command::commands::exec_workflow::ExecWorkflowCommandFrontend>,
        CommandError,
    > {
        let frontend = self.0.run_frontend(run)?;
        assert!((&*frontend as &dyn std::any::Any).is::<InstanceCommandFrontend>());
        Ok(frontend)
    }
    fn run_finished(
        &self,
        run_id: &RunId,
        end: RunEndWire,
        result: Result<CommandOutcome, CommandError>,
    ) {
        self.0.run_finished(run_id, end, result);
    }
}

struct Observer {
    host: Arc<EngineInstanceHost>,
    hub: Arc<TerminalHub>,
    instance: InstanceId,
    viewer: FrontendSession,
    receiver: tokio::sync::mpsc::Receiver<EngineFrame>,
    frames: Vec<EngineFrame>,
    seq: u64,
    scheduled: bool,
}

impl Observer {
    fn pump(&mut self) -> InstanceSnapshot {
        self.host.pump_at(Instant::now());
        // The host's own background pump can run concurrently. Its
        // published projection and enqueue of deltas share the state lock.
        // Drain after the snapshot so every published state in that
        // snapshot has its corresponding wire frame available to us.
        let snapshot = self.host.snapshot(&self.instance).expect("live instance");
        while let Ok(frame) = self.receiver.try_recv() {
            self.frames.push(frame);
        }
        snapshot
    }

    fn run_tab(&self, snapshot: &InstanceSnapshot) -> Option<TabSnapshot> {
        snapshot.tabs.get(usize::from(self.scheduled)).cloned()
    }

    async fn send(&mut self, frame: FrontendFrame) {
        self.seq += 1;
        self.viewer.handle(self.seq, frame).await.unwrap();
    }

    // Answer the ordinary run's pre-existing create/review questions with the
    // same decisions as the captured profile. A scheduled run may only
    // raise a board we explicitly requested.
    fn answer_ordinary_questions(&self, snapshot: &InstanceSnapshot, keep_board: bool) {
        for pending in &snapshot.pending_dialogs {
            if keep_board && matches!(pending.request, DialogRequest::WorkflowControlBoard(_)) {
                continue;
            }
            assert!(!self.scheduled, "captured run asked {:?}", pending.request);
            let answer = match &pending.request {
                DialogRequest::Review(review) => {
                    if review.keys.iter().any(|(key, _)| *key == '\n') {
                        DialogResponse::Char('\n')
                    } else if let Some((key, _)) = review
                        .keys
                        .iter()
                        .find(|(_, label)| label.starts_with("Continue"))
                    {
                        DialogResponse::Char(*key)
                    } else {
                        panic!("unexpected prerequisite review: {review:?}")
                    }
                }
                DialogRequest::WorkflowControlBoard(board) => {
                    let choice = if board.offers(WorkflowChoice::LaunchNext) {
                        WorkflowChoice::LaunchNext
                    } else {
                        assert!(board.offers(WorkflowChoice::FinishWorkflow), "{board:?}");
                        WorkflowChoice::FinishWorkflow
                    };
                    DialogResponse::Workflow(choice)
                }
                DialogRequest::WorkflowStepConfirm(_) => {
                    DialogResponse::Workflow(WorkflowChoice::LaunchNext)
                }
                DialogRequest::YesNo { .. } => DialogResponse::No,
                DialogRequest::MountScope(_) => DialogResponse::MountScope(
                    awman::data::dialog::MountScopeDecision::MountGitRoot,
                ),
                DialogRequest::Custom {
                    title,
                    keys,
                    dismiss_label,
                    ..
                } => {
                    if let Some((key, _)) =
                        keys.iter().find(|(_, label)| label == "Use last commit")
                    {
                        DialogResponse::Char(*key)
                    } else if dismiss_label.to_lowercase().contains("keep") {
                        DialogResponse::Dismissed
                    } else {
                        panic!("unexpected ordinary custom question: {title}, {keys:?}, {dismiss_label}");
                    }
                }
                other => panic!("unexpected ordinary question: {other:?}"),
            };
            assert!(
                pending.request.accepts(&answer),
                "{:?}: {answer:?}",
                pending.request
            );
            self.host
                .answer(&self.instance, &pending.dialog_id, answer, AnsweredBy::Api)
                .unwrap();
        }
    }

    async fn wait_snapshot(
        &mut self,
        description: &str,
        keep_board: bool,
        predicate: impl Fn(&InstanceSnapshot, Option<&TabSnapshot>) -> bool,
    ) -> InstanceSnapshot {
        let last_tab = std::cell::RefCell::new(None);
        wait_for_async_with(
            description,
            WAIT,
            || {
                let snapshot = self.pump();
                let tab = self.run_tab(&snapshot);
                *last_tab.borrow_mut() = tab.clone();
                self.answer_ordinary_questions(&snapshot, keep_board);
                if !description.starts_with("completion") {
                    if let Some(result) = self.frames.iter().find_map(|frame| match frame {
                        EngineFrame::CommandFinished { result, .. } => Some(result),
                        _ => None,
                    }) {
                        panic!(
                            "{description}: run ended early: {result:?}, status: {:?}",
                            tab.as_ref().map(|tab| &tab.status_log)
                        );
                    }
                }
                std::future::ready(predicate(&snapshot, tab.as_ref()).then_some(snapshot))
            },
            || format!("last run tab: {:?}", last_tab.borrow()),
        )
        .await
    }

    /// Extract exactly the live presentation facts, leaving identity,
    /// workspace, launch times, and per-origin prerequisite/review messages
    /// out of the comparison. Cross-check each checkpoint against the
    /// corresponding production deltas (including per-slot OSC status).
    fn presentation(&self, tab: &TabSnapshot) -> serde_json::Value {
        let mut slots: Vec<_> = tab.slots.iter().filter(|slot| !slot.dormant).collect();
        slots.sort_by(|a, b| a.step_name.cmp(&b.step_name));
        assert!(
            self.frames.iter().any(|frame| matches!(frame,
                EngineFrame::Delta(InstanceDelta::Workflow { tab_id, view, .. })
                if tab_id == &tab.tab_id && view == &tab.workflow
            )),
            "snapshot's workflow projection was not published"
        );
        let slots: Vec<_> = slots.into_iter().map(|slot| {
            let launch = slot.launch_metadata();
            assert!(self.frames.iter().any(|frame| matches!(frame,
                EngineFrame::Delta(InstanceDelta::SlotLaunchDescribed { slot_id, launch: described, .. })
                if slot_id == &slot.slot_id && described == &launch
            ) || matches!(frame,
                EngineFrame::Delta(InstanceDelta::SlotLaunched { slot: opened, .. })
                if opened.slot_id == slot.slot_id && opened.launch_metadata() == launch
            )), "missing launch delta for {slot:?}");
            assert!(self.frames.iter().any(|frame| matches!(frame,
                EngineFrame::ProgramStatus { slot_id, status, .. }
                if slot_id == &slot.slot_id && status == &slot.program_status
            )), "missing OSC status frame for {slot:?}");
            let timer = if slot.placement == Some(SlotPlacement::Step) {
                slot.yolo.as_ref()
            } else {
                tab.yolo.as_ref()
            }.unwrap();
            assert!(self.frames.iter().any(|frame| matches!(frame,
                EngineFrame::Delta(InstanceDelta::SlotYolo { slot_id, state: Some(state), .. })
                if slot_id == &slot.slot_id && state == timer
            ) || matches!(frame,
                EngineFrame::Delta(InstanceDelta::Yolo { tab_id, state: Some(state) })
                if tab_id == &tab.tab_id && state == timer
            )), "missing countdown delta for {slot:?}");
            let terminal = slot.terminal_id.as_ref().expect("live PTY");
            let replay = self.hub.snapshot(terminal).unwrap();
            assert!(replay.has_output);
            assert_eq!((replay.cols, replay.rows), (SIZE.cols, SIZE.rows));
            let duration = awman::engine::workflow::program_status::countdown_duration(timer.kind).as_secs();
            assert!((1..=duration).contains(&timer.remaining_secs));
            // Compare at the same timer instant, since independent real
            // clocks may advance between the two snapshots. The observed
            // timer was already checked against its exact wire delta.
            let frame = LiveFrame::new(
                launch.facts.clone(),
                FrameStatus { report: slot.program_status.as_ref(), silent_note: None },
                FrameIndicators { stuck_warning: slot.stuck, countdown_secs: Some(duration) },
                String::new(),
            );
            // The screen carries the actual PTY output, including OSC
            // filtering and replay; it must match at the same window size.
            json!({
                "placement": slot.placement,
                "step": slot.step_name,
                "launch": launch.facts,
                "status": slot.program_status,
                "stuck": slot.stuck,
                "countdown": [json!(timer.kind), json!(timer.step_name)],
                "duration_secs": duration,
                "frames": [
                    frame.titles(FrameLayout::Maximized, 120),
                    frame.titles(FrameLayout::Minimized, 80),
                ],
                "color": format!("{:?}", frame.color()),
                "screen": String::from_utf8_lossy(&replay.screen),
            })
        }).collect();
        json!({
            "phase": tab.execution_phase,
            "workflow": tab.workflow,
            "yolo_mode": tab.yolo_mode,
            "slots": slots,
        })
    }

    async fn stage(
        &mut self,
        steps: &[&str],
        docker: &FakeCli,
    ) -> (serde_json::Value, WorkflowControlBoardState) {
        let snapshot = self
            .wait_snapshot("live countdown(s)", false, |_, tab| {
                tab.is_some_and(|tab| {
                    let live: Vec<_> = tab
                        .slots
                        .iter()
                        .filter(|slot| !slot.dormant && slot.terminal_id.is_some())
                        .collect();
                    live.len() == steps.len()
                        && live.iter().all(|slot| {
                            slot.launch_metadata()
                                .facts
                                .step
                                .as_deref()
                                .is_some_and(|step| steps.contains(&step))
                                && slot.program_status.as_ref().is_some_and(|status| {
                                    status.state == awman::data::program_status::ProgramState::Done
                                })
                                && if slot.placement == Some(SlotPlacement::Step) {
                                    slot.yolo.is_some()
                                } else {
                                    tab.yolo.is_some()
                                }
                        })
                })
            })
            .await;
        let tab = self.run_tab(&snapshot).unwrap();
        let projection = self.presentation(&tab);
        let slot = tab
            .slots
            .iter()
            .find(|slot| slot.launch_metadata().facts.step.as_deref() == Some(steps[0]))
            .unwrap();
        let launch = slot.launch_metadata();
        // Explicit cancel and WCB requests use the existing owner route and
        // fence the launch/generation. No time is advanced by a viewer.
        let parallel = slot.placement == Some(SlotPlacement::Step);
        let timer = if parallel {
            slot.yolo.as_ref()
        } else {
            tab.yolo.as_ref()
        }
        .unwrap();
        self.send(FrontendFrame::CancelCountdown {
            tab_id: tab.tab_id.clone(),
            step_name: parallel.then(|| steps[0].to_owned()),
            generation: Some(timer.generation),
        })
        .await;
        self.wait_snapshot("countdown cancellation", false, |_, current| {
            current.is_some_and(|tab| {
                if parallel {
                    tab.slots
                        .iter()
                        .find(|current| current.slot_id == slot.slot_id)
                        .is_some_and(|current| current.yolo.is_none())
                } else {
                    tab.yolo.is_none()
                }
            })
        })
        .await;
        self.send(FrontendFrame::WorkflowRequest {
            tab_id: tab.tab_id.clone(),
            request: WorkflowRequestWire::OpenControlBoard {
                step_name: steps[0].into(),
                launch_id: Some(launch.launch_id),
            },
        })
        .await;
        let snapshot = self
            .wait_snapshot("requested workflow board", true, |snapshot, _| {
                snapshot
                    .pending_dialogs
                    .iter()
                    .any(|dialog| matches!(dialog.request, DialogRequest::WorkflowControlBoard(_)))
            })
            .await;
        let pending = snapshot
            .pending_dialogs
            .iter()
            .find(|pending| matches!(pending.request, DialogRequest::WorkflowControlBoard(_)))
            .unwrap();
        let DialogRequest::WorkflowControlBoard(board) = &pending.request else {
            unreachable!()
        };
        assert_eq!(pending.tab_id, tab.tab_id);
        assert_eq!(board.focused_step_name, steps[0]);
        assert!(board.can_dismiss);
        assert!(self.frames.iter().any(|frame| matches!(frame, EngineFrame::DialogRequest { dialog_id, request: DialogRequest::WorkflowControlBoard(wire), .. } if dialog_id == &pending.dialog_id && wire == board)));
        self.send(FrontendFrame::DialogResponse {
            dialog_id: pending.dialog_id.clone(),
            response: DialogResponse::Dismissed,
        })
        .await;
        self.wait_snapshot("board resolved", true, |snapshot, _| {
            snapshot.pending_dialogs.is_empty()
        })
        .await;
        assert!(
            docker
                .calls()
                .iter()
                .filter(|call| call.argv.first().is_some_and(|arg| arg == "run")
                    && call.held
                    && call.exit.is_none())
                .count()
                >= steps.len(),
            "board dismissal stopped a producer"
        );
        docker.release();
        (projection, board.clone())
    }
}

async fn run(
    scheduled: bool,
) -> (
    Vec<(serde_json::Value, WorkflowControlBoardState)>,
    serde_json::Value,
) {
    let mut s =
        crate::support::sandbox("command::workflow_context::tab_parity::dynamic_tab_parity");
    let root = s.root().to_path_buf();
    for key in ["TMPDIR", "TEMP", "TMP"] {
        s.env_mut().set(key, &root);
    }
    let docker = s.install_fake(crate::support::fake_cli_exe(), "docker");
    awman_test_support::fakes::docker_network(&docker);
    docker.on(&["image", "inspect"]).stdout("[]\n");
    docker
        .on(&["run", "--rm", "--network", "none"])
        .stdout("git=1\ngh=1\nssh=1\nuid=1000\nuser=awman\n");
    for args in [&["run", "-it"][..], &["run", "--rm", "-it"][..]] {
        docker
            .on(args)
            .console_vt()
            .stdout(
                "\x1b]7501;state=working\x07parity output\r\n\x1b]7501;state=done:msg=ZmluaXNoZWQ=\x07",
            )
            .hold_after_output();
    }
    docker.on(&["rm"]);
    docker.on(&["stop"]);
    let repo = RepoBuilder::new(&s, "project")
        .file("aspec/work-items/0007-seven.md", "# Presentation parity")
        .file(".awman/Dockerfile.claude", "FROM scratch\n")
        .file(".awman/config.json", r#"{"workItems":{"source":"local"},"workflows":{"dynamic":{"agentsToModels":{"claude":["claude-sonnet-4-6"]}}}}"#)
        .init();
    ConfigTree::new()
        .global(json!({"agents":{"auth":{"refresh":{"enabled":false}}}}))
        .write(&s, None);
    let env: EnvSnapshot = crate::support::env_snapshot(&s);
    let session = Session::open_at_git_root(
        repo.path().to_path_buf(),
        repo.path().to_path_buf(),
        SessionOpenOptions {
            env: Some(env.clone()),
            ..Default::default()
        },
    )
    .unwrap();
    let (mut engines, runtime) = engines(&s, &session, scheduled.then_some(true), false);
    let config = session.effective_config();
    engines.global_config = Arc::new(
        awman::data::config::effective::process_binding::ProcessBinding::from_config(&config)
            .unwrap()
            .snapshot(&config),
    );
    *runtime.parity_release.lock().unwrap() = Some(docker.dir().join("release"));
    let hub = Arc::new(TerminalHub::new(TerminalHubConfig::default()));
    let host = EngineInstanceHost::new(HostParts {
        hub: hub.clone(),
        catalogue: CommandCatalogue::get(),
        registry: IntegrationRegistry::compiled_in(),
        opener: Arc::new(Opener {
            engines: engines.clone(),
            session,
        }),
        executor: None,
        build: "tab-parity".into(),
    });
    let store = Arc::new(TaskStore::open(&s.work().join("tasks.db")).unwrap());
    store.migrate().unwrap();
    let resident = scheduled.then(|| {
        SquadTabSet::start(
            host.clone(),
            engines.clone(),
            env.clone(),
            Arc::new(TuiPresentation),
            store.clone(),
        )
        .unwrap()
    });
    let (tx, receiver) = tokio::sync::mpsc::channel(2048);
    let mut hello = crate::squad::resident::hello();
    hello.term_size = SIZE;
    hello.stdin_is_tty = true;
    hello.stdout_is_tty = true;
    let instance = if let Some(set) = &resident {
        set.id().clone()
    } else {
        hello.role = FrontendRole::Primary;
        hello.view = None;
        hello.cwd = repo.path().to_owned();
        hello.env = env.to_hello_env();
        host.create_instance(Default::default()).unwrap()
    };
    let viewer = host
        .attach_frontend(instance.clone(), hello, tx)
        .await
        .unwrap();
    let mut observer = Observer {
        host: host.clone(),
        hub,
        instance,
        viewer,
        receiver,
        frames: vec![],
        seq: 1,
        scheduled,
    };
    let job = if let Some(set) = &resident {
        let now = chrono::Utc::now();
        store
            .create(&Task {
                id: TaskId::new(),
                name: "parity-task".into(),
                description: "Generate parity workflow".into(),
                repo_scope: repo.path().to_owned(),
                mount_scope: MountScope::GitRoot,
                overlays: vec![],
                interval_secs: 60,
                status: TaskStatus::Active,
                agent: Some("claude".into()),
                model: Some("claude-sonnet-4-6".into()),
                created_at: now,
                updated_at: now,
                last_run_at: None,
                trigger_requested_at: None,
                backoff_until: None,
                last_run_status: None,
                last_run_phase: None,
                building_image: None,
                unmet_env: vec![],
                prerequisites: None,
            })
            .unwrap();
        let scheduler = SquadScheduler::new(
            store.clone(),
            SquadPaths::from_env(&env).unwrap(),
            Arc::new(LocalTaskEvaluator::new(
                engines,
                env.clone(),
                Arc::new(CheckedFrontends(set.clone())),
            )),
            env,
        );
        Some(tokio::spawn(async move { scheduler.evaluate_due().await }))
    } else {
        let tab_id = observer.pump().tabs[0].tab_id.clone();
        observer.send(FrontendFrame::Submit {
            tab_id, pty_size: SIZE,
            input: SubmitInput::CommandBox { raw: "exec workflow --dynamic --work-item 7 --leader claude::claude-sonnet-4-6 --agent claude --prerequisite-identity deny --prerequisite-ssh deny --prerequisite-token deny --prerequisite-unresolved warn".into() },
        }).await;
        None
    };
    let mut stages = Vec::new();
    for steps in [&["leader"][..], &["first"][..], &["left", "right"][..]] {
        stages.push(observer.stage(steps, &docker).await);
    }
    let snapshot = observer
        .wait_snapshot("completion of the graph", false, |snapshot, _| {
            snapshot.running_jobs == 0
        })
        .await;
    let tab = observer.run_tab(&snapshot).unwrap();
    assert!(
        matches!(
            tab.execution_phase,
            ExecutionPhase::Done { exit_code: 0, .. }
        ),
        "{tab:?}"
    );
    assert!(tab.yolo.is_none());
    assert_eq!(runtime.launches.lock().unwrap().len(), 4);
    let result = observer
        .frames
        .iter()
        .find_map(|frame| match frame {
            EngineFrame::CommandFinished { tab_id, result } if tab_id == &tab.tab_id => {
                Some(result)
            }
            _ => None,
        })
        .expect("command completion frame");
    assert_eq!(result.exit_code, 0, "{result:?}");
    assert!(result.error.is_none(), "{result:?}");
    assert_eq!(
        result.outcome.as_ref().unwrap()["payload"]
            .get("leader_verdict")
            .is_some(),
        scheduled
    );
    // The shared group/slot lifecycle events must be present exactly once
    // for the parallel group even though its two peers can finish in either order.
    let groups = observer
        .frames
        .iter()
        .filter_map(|frame| match frame {
            EngineFrame::Delta(InstanceDelta::GroupStarted { tab_id }) if tab_id == &tab.tab_id => {
                Some("started")
            }
            EngineFrame::Delta(InstanceDelta::GroupFinished { tab_id })
                if tab_id == &tab.tab_id =>
            {
                Some("finished")
            }
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(groups, ["started", "finished"]);
    let completion = json!({"phase":tab.execution_phase, "workflow":tab.workflow, "yolo_mode":tab.yolo_mode, "groups":groups});
    if let Some(job) = job {
        tokio::time::timeout(WAIT, job).await.unwrap().unwrap();
        let runs = store.runs_for("parity-task", 1).unwrap();
        assert_eq!(runs[0].status, RunStatus::WorkflowExecuted);
        assert_eq!(runs[0].reason.as_deref(), Some("parity verdict"));
        assert_eq!(tab.closing.as_ref().unwrap().reason, RunEndWire::Completed);
        host.pump_at(Instant::now() + Duration::from_secs(31));
        assert_eq!(host.snapshot(&observer.instance).unwrap().tabs.len(), 1);
    }
    observer.viewer.disconnected();
    if let Some(set) = resident {
        set.stop();
    }
    crate::squad::resident::close_store(store);
    s.finish();
    (stages, completion)
}

#[test]
fn dynamic_tab_parity() {
    // Match the command worker stack size for dynamic generated workflows.
    std::thread::Builder::new()
        .stack_size(16 * 1024 * 1024)
        .spawn(|| {
            tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .thread_stack_size(16 * 1024 * 1024)
                .build()
                .unwrap()
                .block_on(async {
                    let ordinary = run(false).await;
                    let task = run(true).await;
                    assert_eq!(ordinary, task);
                });
        })
        .unwrap()
        .join()
        .unwrap();
}
