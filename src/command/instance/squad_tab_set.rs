//! The feature's lease on one primary-less instance. All changes to its
//! run index and relays are published under the same instance lock.
use super::*;
use crate::command::{
    commands::{
        exec_workflow::ExecWorkflowCommandFrontend,
        squad::evaluation::{SquadRunFrontends, SquadRunStart},
    },
    dispatch::{CommandOutcome, Engines},
    instance::feeds::TabCommandFeeds,
};
use crate::data::{
    daemon_state::FeatureName,
    fs::{RunId, TaskStore},
    instance_snapshot::{RunEndWire, TabClosingWire},
    session::Session,
    squad_tabs::{SquadRunTab, SquadTabSetWire},
    terminal::{TerminalOwner, TerminalOwnerInfo},
};

pub const RUN_TAB_CLOSE_GRACE: Duration = Duration::from_secs(30);
pub const DASHBOARD_REFUSAL: &str = "The Squad dashboard cannot be closed.";

pub(super) struct ResidentTabs {
    pub(super) wire: SquadTabSetWire,
    store: Arc<TaskStore>,
    store_revision: u64,
}

impl ResidentTabs {
    fn changed(&mut self) -> InstanceDelta {
        self.wire.revision += 1;
        InstanceDelta::SquadTabSet(self.wire.clone())
    }

    pub(super) fn remove(&mut self, tab: &TabId) -> InstanceDelta {
        self.wire.runs.retain(|r| &r.tab_id != tab);
        self.changed()
    }

    pub(super) fn refresh(&mut self) -> Option<InstanceDelta> {
        let revision = self.store.change_counter()?;
        if revision == self.store_revision {
            return None;
        }
        self.store_revision = revision;
        self.wire.dashboard_revision += 1;
        Some(self.changed())
    }
}

impl EngineInstanceHost {
    /// In-memory environment changes do not touch the task database.
    pub fn invalidate_resident_dashboard(&self) {
        let instances = self.instances.lock().unwrap_or_else(|p| p.into_inner());
        for hosted in instances.iter() {
            let mut state = hosted.state();
            if let Some(resident) = state.resident.as_mut() {
                resident.wire.dashboard_revision += 1;
                let delta = resident.changed();
                state.broadcast(&EngineFrame::Delta(delta), None);
            }
        }
    }
}

pub struct SquadTabSet {
    host: Arc<EngineInstanceHost>,
    id: InstanceId,
}

impl SquadTabSet {
    /// Called once per feature start, before scheduling. No Hello, startup
    /// command, project binding, engine permit or primary grace is involved.
    pub fn start(
        host: Arc<EngineInstanceHost>,
        engines: Engines,
        env: EnvSnapshot,
        presentation: Arc<dyn InstancePresentation>,
        store: Arc<TaskStore>,
    ) -> Result<Arc<Self>, CommandError> {
        let dashboard = Session::open_squad_root(&env)?;
        let hosted =
            EngineInstanceHost::new_instance(Annotations::new(), FrontendLifecycle::resident());
        let id = hosted.id.clone();
        let instance = EngineInstance::new_hosted(
            InstanceParts {
                catalogue: host.catalogue,
                engines,
                session_manager: Arc::new(SessionManager::in_memory(env.clone())),
                runtime: tokio::runtime::Handle::current(),
                env: Arc::new(move || env.clone()),
                presentation,
            },
            HostedOptions {
                id: id.clone(),
                kind: FrontendKind::SQUAD_LOCAL,
                hub: Some(host.hub.clone()),
                executor: None,
            },
        );
        instance.set_wake(host.wake.clone());
        instance.adopt_session(&dashboard);
        let tab_id = instance
            .tab_id_for(&dashboard.id())
            .expect("registered session");
        let mut relay = TabRelay::new(
            tab_id.clone(),
            &dashboard,
            TabKindWire::Dashboard,
            TabCommandFeeds::new(),
            None,
            (80, 24),
        );
        relay.pin("squad".into(), Some(DASHBOARD_REFUSAL.into()));
        {
            let mut state = hosted.state();
            state.instance = Some(instance);
            state.tabs.push(relay);
            state.resident = Some(ResidentTabs {
                wire: SquadTabSetWire {
                    revision: 1,
                    dashboard_tab: tab_id,
                    runs: Vec::new(),
                    dashboard_revision: store.change_counter().unwrap_or_default(),
                },
                store_revision: store.change_counter().unwrap_or_default(),
                store,
            });
        }
        host.ensure_pump();
        // The dashboard is already in the first snapshot a caller can see.
        let mut instances = host.instances.lock().unwrap_or_else(|p| p.into_inner());
        if instances.iter().any(|h| h.state().lifecycle.is_resident()) {
            return Err(CommandError::Other("Squad is already running".into()));
        }
        instances.push(hosted);
        drop(instances);
        Ok(Arc::new(Self { host, id }))
    }

    pub fn id(&self) -> &InstanceId {
        &self.id
    }

    pub fn stop(&self) {
        let _ = self
            .host
            .end_instance(&self.id, QuitReason::FeatureStopped, true);
    }
}

impl Drop for SquadTabSet {
    fn drop(&mut self) {
        self.stop();
    }
}

impl SquadRunFrontends for SquadTabSet {
    fn run_frontend(
        &self,
        run: &SquadRunStart,
    ) -> Result<Box<dyn ExecWorkflowCommandFrontend>, CommandError> {
        let size = run
            .interaction
            .pty_size
            .ok_or_else(|| CommandError::Other("A task requires an interactive terminal".into()))?;
        let parsed = crate::command::dispatch::parsed_input::parse(
            "exec workflow --dynamic --yolo",
            self.host.catalogue,
        )?;
        let hosted = self.host.find(&self.id).ok_or(CommandError::Aborted)?;
        let mut state = hosted.state();
        let instance = state.running().map_err(|_| CommandError::Aborted)?;
        let resident = state.resident.as_ref().ok_or(CommandError::Aborted)?;
        if resident.wire.runs.iter().any(|r| r.run_id == run.run_id)
            || instance.tab_id_for(&run.session.id()).is_some()
        {
            return Err(CommandError::Other("This run already has a tab".into()));
        }
        let owner = TerminalOwnerInfo {
            owner: TerminalOwner::Run(run.run_id.clone()),
            feature: FeatureName::Squad,
            source: None,
            attempt: 1,
            allow_remote_input: false,
        };
        let mut session = run.session.clone();
        session
            .state_mut()
            .begin_command(parsed.path.join(" "), Vec::new());
        instance.adopt_session(&session);
        let tab_id = instance
            .tab_id_for(&session.id())
            .expect("registered session");
        let feeds = TabCommandFeeds {
            command_cancel: run.cancel.clone(),
            ..Default::default()
        };
        let mut prepared =
            instance.adopt_run(&session, parsed, feeds.clone(), size, owner.clone())?;
        prepared.submitted.display.unattended = true;
        prepared.frontend = prepared
            .frontend
            .with_preset_answers(run.preset.clone())
            .with_run_log_dir(run.run_log_dir.clone());
        prepared.submitted.slot_io.stdout_rx.log =
            prepared.frontend.logs.as_ref().map(|l| l.launch.clone());
        let mut relay = TabRelay::new(
            tab_id.clone(),
            &session,
            TabKindWire::Normal,
            feeds,
            Some(self.host.hub.clone()),
            size,
        );
        relay.pin(run.task_name.clone(), None);
        relay.adopt(owner, prepared.result_tx);
        // As for an ordinary opened instance tab, bind the command before
        // publishing TabOpened. A presenter must be able to adopt the
        // command and its initial slot from that first snapshot.
        let events = relay.bind(prepared.submitted);
        state.tabs.push(relay);
        let resident = state.resident.as_mut().expect("resident");
        resident.wire.runs.push(SquadRunTab {
            task_id: run.task.clone(),
            task_name: run.task_name.clone(),
            run_id: run.run_id.clone(),
            tab_id: tab_id.clone(),
            session_id: session.id(),
        });
        let delta = resident.changed();
        let mut outbox = Outbox::default();
        self.host.apply_events(
            &hosted,
            &mut state,
            vec![InstanceEvent::TabOpened { tab_id }],
            &mut outbox,
        );
        state.broadcast(&EngineFrame::Delta(delta), None);
        self.host
            .apply_events(&hosted, &mut state, events, &mut outbox);
        drop(state);
        self.host.dispatch_presenter_events(&self.id, outbox);
        Ok(Box::new(prepared.frontend))
    }

    fn run_finished(
        &self,
        run_id: &RunId,
        end: RunEndWire,
        result: Result<CommandOutcome, CommandError>,
    ) {
        let Some(hosted) = self.host.find(&self.id) else {
            return;
        };
        let mut state = hosted.state();
        let Ok(instance) = state.running() else {
            return;
        };
        let Some(resident) = &state.resident else {
            return;
        };
        let Some(run) = resident.wire.runs.iter().find(|r| &r.run_id == run_id) else {
            return;
        };
        let tab_id = run.tab_id.clone();
        let closing = TabClosingWire {
            reason: end,
            remaining_secs: RUN_TAB_CLOSE_GRACE.as_secs(),
            generation: resident.wire.revision,
        };
        let Some(relay) = state.tab_mut(&tab_id) else {
            return;
        };
        let session = relay.session_id();
        instance.finish_adopted(
            session,
            result
                .as_ref()
                .map_or_else(|e| i32::from(e.exit_code()), CommandOutcome::exit_code),
        );
        relay.finish_adopted(result, closing.clone());
        let events = relay.pump(instance.session_snapshot(&session).as_ref());
        let mut outbox = Outbox::default();
        self.host
            .apply_events(&hosted, &mut state, events, &mut outbox);
        state.broadcast(
            &EngineFrame::Delta(InstanceDelta::TabClosing {
                tab_id,
                closing: Some(closing),
            }),
            None,
        );
        drop(state);
        self.host.dispatch_presenter_events(&self.id, outbox);
    }
}
