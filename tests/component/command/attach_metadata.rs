//! Attach facts and status use target records and the ordered terminal feed.
use awman::command::{commands::attach::AttachSlot, terminals::TerminalStatusFeed};
use awman::data::{
    automation::{AutomationState, StatusSource},
    automation_records::AutomationSnapshot,
    config::runtime::RuntimeKind,
    ids::TerminalId,
    program_status::{BlockedKind, ProgramState},
    terminal::{TerminalFrame, TerminalOwner, TerminalRecord, TerminalState},
};
use std::time::{Duration, Instant};

#[test]
fn ordinary_and_follow_attach_use_the_recorded_custom_agent_model_and_target_runtime() {
    let s = crate::support::sandbox("command::attach_metadata::ordinary_and_follow_attach_use_the_recorded_custom_agent_model_and_target_runtime");
    let viewer_runtime = RuntimeKind::Docker;
    let record = TerminalRecord {
        credential_updates: None,
        automation: None,
        id: TerminalId::new(),
        owner_id: TerminalOwner::Command(awman::data::ids::CommandId::new()),
        feature: awman::data::daemon_state::FeatureName::Engine,
        source: None,
        agent: "custom-reviewer".into(),
        model: Some("actual-model".into()),
        runtime: Some(RuntimeKind::BuiltinExperimental),
        launch: None,
        attempt: 1,
        cols: 80,
        rows: 24,
        state: TerminalState::Open,
        exit_code: None,
        created_at: awman_time::Utc::now(),
        allow_remote_input: false,
    };
    for key in ["attach", "leader:term_target"] {
        let slot = AttachSlot::from_record(key.into(), &record);
        assert_eq!(slot.launch.subject.label(), Some("custom-reviewer"));
        assert_eq!(
            slot.launch.subject.agent().unwrap().model.as_deref(),
            Some("actual-model")
        );
        assert_eq!(slot.launch.runtime, Some(RuntimeKind::BuiltinExperimental));
        assert_ne!(slot.launch.runtime, Some(viewer_runtime));
    }
    // A terminal an older daemon retained on the removed Docker Sandboxes
    // runtime: readable, runtime unknown, never the viewer's or another.
    for retired in ["sbx", "docker-sbx-experimental"] {
        let mut wire = serde_json::to_value(&record).unwrap();
        wire["runtime"] = serde_json::json!(retired);
        let retained: TerminalRecord = serde_json::from_value(wire).unwrap();
        assert_eq!(retained.runtime, None, "{retired}");
        assert_eq!(
            AttachSlot::from_record("attach".into(), &retained)
                .launch
                .runtime,
            None,
            "{retired}"
        );
    }
    let mut older = serde_json::to_value(record).unwrap();
    older.as_object_mut().unwrap().remove("runtime");
    let older: TerminalRecord = serde_json::from_value(older).unwrap();
    assert_eq!(
        AttachSlot::from_record("attach".into(), &older)
            .launch
            .runtime,
        None
    );
    s.finish();
}

#[test]
fn history_live_clear_and_reconnect_status_follow_the_stream_without_parsing_repaints() {
    let now = Instant::now();
    let mut feed = TerminalStatusFeed::new();
    feed.observe(
        &TerminalFrame::History {
            bytes: b"\x1b]7501;state=work".to_vec(),
            truncated: false,
        },
        now,
    );
    assert!(feed.poll(now).is_none());
    feed.observe(
        &TerminalFrame::Snapshot {
            has_output: true,
            cols: 80,
            rows: 24,
            screen: b"\x1bc".to_vec(),
        },
        now,
    );
    feed.observe(
        &TerminalFrame::Output {
            bytes: b"ing\x07".to_vec(),
        },
        now,
    );
    assert_eq!(
        feed.poll(now).unwrap().unwrap().state,
        ProgramState::Working
    );
    feed.observe(
        &TerminalFrame::Output {
            bytes: b"\x1b]7501;state=clear\x07".to_vec(),
        },
        now,
    );
    assert_eq!(feed.poll(now + Duration::from_secs(1)), Some(None));
    feed.observe(
        &TerminalFrame::Output {
            bytes: b"\x1b]7501;state=error\x07".to_vec(),
        },
        now,
    );
    assert_eq!(
        feed.poll(now + Duration::from_secs(2))
            .unwrap()
            .unwrap()
            .state,
        ProgramState::Error
    );
    feed.observe(&TerminalFrame::Lagged, now);
    assert_eq!(feed.poll(now + Duration::from_secs(3)), Some(None));
    assert!(TerminalStatusFeed::new().poll(now).is_none());
}

#[test]
fn automation_state_publishes_native_status_and_best_effort_keeps_accepted_osc_status() {
    let fixture: serde_json::Value =
        serde_json::from_str(include_str!("../../fixtures/terminal-frames.json")).unwrap();
    let mut snapshot: AutomationSnapshot =
        serde_json::from_value(fixture["automation_examples"]["snapshot"].clone()).unwrap();
    let now = Instant::now();
    let mut feed = TerminalStatusFeed::new();
    snapshot.status_source = StatusSource::Native;
    snapshot.state = AutomationState::BlockedPermission;
    feed.observe(
        &TerminalFrame::AutomationState {
            snapshot: Box::new(snapshot.clone()),
        },
        now,
    );
    let status = feed.poll(now).unwrap().unwrap();
    assert_eq!(status.state, ProgramState::Blocked);
    assert_eq!(status.kind, Some(BlockedKind::Permission));
    snapshot.state = AutomationState::Unknown;
    snapshot.revision += 1;
    feed.observe(
        &TerminalFrame::AutomationState {
            snapshot: Box::new(snapshot.clone()),
        },
        now,
    );
    assert_eq!(feed.poll(now + Duration::from_secs(1)), Some(None));
    snapshot.status_support = awman::data::automation::StatusSupport::BestEffort;
    snapshot.status_source = StatusSource::Osc7501;
    snapshot.revision += 1;
    feed.observe(
        &TerminalFrame::AutomationState {
            snapshot: Box::new(snapshot),
        },
        now,
    );
    feed.observe(
        &TerminalFrame::Output {
            bytes: b"\x1b]7501;state=working\x07".to_vec(),
        },
        now,
    );
    assert_eq!(
        feed.poll(now + Duration::from_secs(2))
            .unwrap()
            .unwrap()
            .state,
        ProgramState::Working
    );
}
