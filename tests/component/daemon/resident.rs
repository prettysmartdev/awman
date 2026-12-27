use super::support::Api;
use awman::{
    command::{commands::squad::gateway::TaskGateway, instance::squad_tab_set::DASHBOARD_REFUSAL},
    data::{
        daemon_state::{FeatureName, FeatureState},
        frontend_protocol::*,
        instance_snapshot::tab_close_rule,
    },
    engine::daemon::features::engine::{EngineHost, EngineStopReason},
};
use serde_json::json;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn dashboard_is_owned_by_the_feature_even_with_engine_off() {
    let s = crate::support::sandbox(
        "daemon::resident::dashboard_is_owned_by_the_feature_even_with_engine_off",
    );
    let api = Api::with_config(
        &s,
        json!({"daemon":{"features":{"engine":{"enabled":false},"squad":{"enabled":true}}}}),
    )
    .await;
    let local = api.serve_owner_on_private_address(&s).await;
    let host = api.api.runtime.engine_host().clone();
    let id = api
        .api
        .runtime
        .squad()
        .gateway
        .status()
        .await
        .unwrap()
        .squad_instance_id
        .unwrap();
    let (_, status) = api
        .request_at(&local.base, "GET", "/v1/status", None, None, None)
        .await;
    assert_eq!(
        status["features"]["squad"]["detail"]["squad_instance_id"],
        json!(id)
    );
    assert_eq!(
        api.api.runtime.feature_state(FeatureName::Engine).state,
        FeatureState::Off
    );
    let (code, list) = api
        .request_at(&local.base, "GET", "/v1/engine/instances", None, None, None)
        .await;
    assert_eq!(code, 200, "{list}");
    assert_eq!(list["items"][0]["resident"], true);
    let path = format!("/v1/engine/instances/{id}");
    let (code, detail) = api
        .request_at(&local.base, "GET", &path, None, None, None)
        .await;
    assert_eq!(code, 200, "{detail}");
    assert!(detail["squad"]["dashboard_tab"].is_string(), "{detail}");
    let snapshot = host.snapshot(&id).unwrap();
    let tab = &snapshot.tabs[0];
    assert_eq!(tab.tab_id, snapshot.squad.unwrap().dashboard_tab);
    assert_eq!(tab.kind, TabKindWire::Dashboard);
    assert!(!tab.closable && !tab.submittable);
    assert_eq!(
        tab_close_rule(tab).unwrap_err().to_string(),
        DASHBOARD_REFUSAL
    );
    assert_eq!(
        host.close_tab(&id, &tab.tab_id).unwrap_err().to_string(),
        DASHBOARD_REFUSAL
    );
    let request = UiRequest::CloseTab {
        tab_id: tab.tab_id.clone(),
    };
    let (code, body) = api
        .request_at(
            &local.base,
            "POST",
            &format!("{path}/ui_requests"),
            None,
            None,
            Some(json!(request)),
        )
        .await;
    assert_eq!(code, 400, "{body}");
    assert_eq!(body["code"], "tab_not_closable");
    assert!(body.to_string().contains(DASHBOARD_REFUSAL));
    let (_, body) = api
        .request_at(&local.base, "DELETE", &path, None, None, None)
        .await;
    assert_eq!(body["code"], "instance_resident");
    let key = awman::command::daemon_api::keys::keys_create(&api.api, "engine").unwrap();
    s.redact(&key.key);
    assert_ne!(api.get(&path, Some(&key.key)).await.0, 200);
    let (tx, mut rx) = tokio::sync::mpsc::channel(64);
    let hello = crate::squad::resident::hello();
    assert!(host
        .attach_frontend_for(id.clone(), hello.clone(), tx.clone(), true)
        .await
        .is_err());
    let mut primary = hello.clone();
    primary.role = FrontendRole::Primary;
    assert!(host
        .attach_frontend(id.clone(), primary, tx.clone())
        .await
        .is_err());
    host.stop_now(EngineStopReason::Disabled).await;
    let viewer = host.attach_frontend(id.clone(), hello, tx).await.unwrap();
    assert!(host.activity().is_idle());
    for (n, frame) in [
        FrontendFrame::CloseTab {
            tab_id: tab.tab_id.clone(),
        },
        FrontendFrame::UiRequest(request),
        FrontendFrame::Quit,
    ]
    .into_iter()
    .enumerate()
    {
        viewer.handle(n as u64 + 2, frame).await.unwrap();
    }
    let mut refusals = 0;
    let mut quit = false;
    while let Ok(frame) = rx.try_recv() {
        if let EngineFrame::Notice { text, .. } = frame {
            refusals += usize::from(text.contains(DASHBOARD_REFUSAL));
            quit |= text.contains("instance_resident");
        }
    }
    assert_eq!(refusals, 2);
    assert!(quit);
    assert_eq!(host.snapshot(&id).unwrap().tabs.len(), 1);
    local.stop().await;
    api.shutdown().await;
    assert!(host.snapshot(&id).is_none());
    assert!(matches!(
        rx.recv().await,
        Some(EngineFrame::Detach(DetachReasonWire::InstanceEnded))
    ));
    drop(viewer);
    s.finish();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn lagging_frontend_rejoins_the_same_resident_at_a_current_revision() {
    use awman::data::instance_snapshot::InstanceDelta;
    use std::time::Duration;
    let s = crate::support::sandbox(
        "daemon::resident::lagging_frontend_rejoins_the_same_resident_at_a_current_revision",
    );
    let api = Api::with_config(
        &s,
        json!({"daemon":{"features":{"squad":{"enabled":true}}}}),
    )
    .await;
    let host = api.api.runtime.engine_host();
    let id = api
        .api
        .runtime
        .squad()
        .gateway
        .status()
        .await
        .unwrap()
        .squad_instance_id
        .unwrap();
    let (tx, mut rx) = tokio::sync::mpsc::channel(2);
    let first = host
        .attach_frontend(id.clone(), crate::squad::resident::hello(), tx)
        .await
        .unwrap();
    assert!(matches!(rx.recv().await, Some(EngineFrame::Welcome { .. })));
    assert!(matches!(rx.recv().await, Some(EngineFrame::Snapshot(_))));
    let capabilities = FrontendFrame::Capabilities {
        capabilities: ENGINE_FRONTEND_CAPABILITIES
            .iter()
            .map(|s| s.to_string())
            .collect(),
    };
    first.handle(2, capabilities.clone()).await.unwrap();
    let Some(EngineFrame::Snapshot(initial)) = rx.recv().await else {
        panic!("missing snapshot")
    };
    host.invalidate_resident_dashboard();
    let Some(EngineFrame::SequencedDelta {
        state_seq,
        delta: InstanceDelta::SquadTabSet(index),
    }) = rx.recv().await
    else {
        panic!("missing dashboard delta")
    };
    assert_eq!(state_seq, initial.state_seq + 1);
    assert!(index.dashboard_revision > initial.squad.unwrap().dashboard_revision);

    // This frontend stops draining; overflow must fence it immediately.
    for _ in 0..5 {
        host.invalidate_resident_dashboard();
    }
    tokio::time::timeout(Duration::from_secs(3), first.subscription_lagged())
        .await
        .unwrap();
    assert!(first.handle(3, FrontendFrame::Quit).await.is_err());
    first.disconnected();

    // Two new frontends read one authoritative state, and both receive the
    // next update without a refresh.
    let (a_tx, mut a_rx) = tokio::sync::mpsc::channel(64);
    let (b_tx, mut b_rx) = tokio::sync::mpsc::channel(64);
    let a = host
        .attach_frontend(id.clone(), crate::squad::resident::hello(), a_tx)
        .await
        .unwrap();
    let b = host
        .attach_frontend(id.clone(), crate::squad::resident::hello(), b_tx)
        .await
        .unwrap();
    a.handle(2, capabilities.clone()).await.unwrap();
    b.handle(2, capabilities).await.unwrap();
    async fn latest(
        rx: &mut tokio::sync::mpsc::Receiver<EngineFrame>,
    ) -> awman::data::instance_snapshot::InstanceSnapshot {
        let mut snapshots = 0;
        loop {
            if let Some(EngineFrame::Snapshot(snapshot)) = rx.recv().await {
                snapshots += 1;
                if snapshots == 2 {
                    return snapshot;
                }
            }
        }
    }
    let (a_snapshot, b_snapshot) = tokio::time::timeout(Duration::from_secs(3), async {
        tokio::join!(latest(&mut a_rx), latest(&mut b_rx))
    })
    .await
    .unwrap();
    assert_eq!(a_snapshot.squad, b_snapshot.squad);
    assert_eq!(a_snapshot.tabs, b_snapshot.tabs);
    host.invalidate_resident_dashboard();
    let a_delta = a_rx.recv().await.unwrap();
    let b_delta = b_rx.recv().await.unwrap();
    assert_eq!(a_delta, b_delta);
    assert!(matches!(
        a_delta,
        EngineFrame::SequencedDelta {
            delta: InstanceDelta::SquadTabSet(_),
            ..
        }
    ));
    a.disconnected();
    b.disconnected();
    api.shutdown().await;
    s.finish();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn concurrent_dashboard_edits_require_the_revision_the_user_read() {
    use awman::data::fs::task_store::{MountScope, Task, TaskStatus};
    use awman::data::ids::TaskId;
    let s = crate::support::sandbox(
        "daemon::resident::concurrent_dashboard_edits_require_the_revision_the_user_read",
    );
    let api = Api::with_config(
        &s,
        json!({"daemon":{"features":{"squad":{"enabled":true}}}}),
    )
    .await;
    let local = api.serve_owner_on_private_address(&s).await;
    let now = awman::data::wire::now();
    let task = Task {
        id: TaskId::new(),
        name: "daily".into(),
        description: "original".into(),
        repo_scope: s.work().to_path_buf(),
        mount_scope: MountScope::Directory,
        overlays: vec![],
        interval_secs: 3600,
        status: TaskStatus::Paused,
        agent: None,
        model: None,
        backoff_until: None,
        created_at: now,
        updated_at: now,
        last_run_at: None,
        trigger_requested_at: None,
        last_run_status: None,
        last_run_phase: None,
        building_image: None,
        unmet_env: vec![],
        prerequisites: None,
    };
    api.api.runtime.core().task_store().create(&task).unwrap();
    let path = format!("/v1/squad/tasks/{}", task.id);
    let (_, current) = api
        .request_at(&local.base, "GET", &path, None, None, None)
        .await;
    let timestamp = current["updated_at"].clone();
    let (a, b) = tokio::join!(
        api.request_at(
            &local.base,
            "PATCH",
            &path,
            None,
            None,
            Some(json!({"description":"first","expected_updated_at":timestamp}))
        ),
        api.request_at(
            &local.base,
            "PATCH",
            &path,
            None,
            None,
            Some(json!({"description":"second","expected_updated_at":timestamp}))
        )
    );
    assert!(matches!((a.0, b.0), (200, 409) | (409, 200)), "{a:?} {b:?}");
    let (winner, refused) = if a.0 == 200 { (a.1, b.1) } else { (b.1, a.1) };
    assert_eq!(refused["code"], "task_changed");
    let (_, current) = api
        .request_at(&local.base, "GET", &path, None, None, None)
        .await;
    assert_eq!(current["description"], winner["description"]);
    assert_ne!(current["updated_at"], timestamp);
    let host = api.api.runtime.engine_host();
    let id = api
        .api
        .runtime
        .squad()
        .gateway
        .status()
        .await
        .unwrap()
        .squad_instance_id
        .unwrap();
    let before = host
        .snapshot(&id)
        .unwrap()
        .squad
        .unwrap()
        .dashboard_revision;
    let (code, reply) = api
        .request_at(&local.base, "DELETE", "/v1/squad/env", None, None, None)
        .await;
    assert!(code == 200 || code == 204, "{reply}");
    assert!(
        host.snapshot(&id)
            .unwrap()
            .squad
            .unwrap()
            .dashboard_revision
            > before
    );
    local.stop().await;
    api.shutdown().await;
    s.finish();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn keyed_engine_tab_open_retries_create_one_tab() {
    let s =
        crate::support::sandbox("daemon::resident::keyed_engine_tab_open_retries_create_one_tab");
    let api = Api::with_config(
        &s,
        json!({"daemon":{"features":{"engine":{"enabled":true}}}}),
    )
    .await;
    let local = api.serve_owner_on_private_address(&s).await;
    let host = api.api.runtime.engine_host();
    let id = host.create_instance(Default::default()).unwrap();
    let mut hello = crate::squad::resident::hello();
    hello.role = FrontendRole::Primary;
    hello.view = None;
    hello.cwd = s.work().to_path_buf();
    hello.env = HelloEnv::from_pairs(s.env().iter().map(|(key, value)| {
        (
            key.to_string_lossy().into_owned(),
            value.to_string_lossy().into_owned(),
        )
    }));
    let (tx, _rx) = tokio::sync::mpsc::channel(256);
    let primary = host.attach_frontend(id.clone(), hello, tx).await.unwrap();
    let baseline = host.snapshot(&id).unwrap().tabs.len();
    let request_id = uuid::Uuid::new_v4();
    let request = json!(UiRequest::OpenTab {
        dir: s.work().to_path_buf(),
        request_id: Some(request_id)
    });
    let path = format!("/v1/engine/instances/{id}/ui_requests");
    let (a, b) = tokio::join!(
        api.request_at(
            &local.base,
            "POST",
            &path,
            None,
            None,
            Some(request.clone())
        ),
        api.request_at(&local.base, "POST", &path, None, None, Some(request))
    );
    assert_eq!(a.0, 200, "{a:?}");
    assert_eq!(b.0, 200, "{b:?}");
    let snapshot = host.snapshot(&id).unwrap();
    assert_eq!(snapshot.tabs.len(), baseline + 1);
    assert_eq!(
        snapshot
            .tabs
            .iter()
            .filter(|tab| tab.open_request_id == Some(request_id))
            .count(),
        1
    );
    primary.disconnected();
    local.stop().await;
    api.shutdown().await;
    s.finish();
}
