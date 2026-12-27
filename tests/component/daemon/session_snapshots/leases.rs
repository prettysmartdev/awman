//! What a session still has on its way to the remote when its lease ends.
use super::*;

const COMMANDS: &str = "/v1/worker/commands";

fn lease(epoch: u64) -> Value {
    json!({"owner": format!("owner-{epoch}"), "epoch": epoch, "ttl_ms": 600_000})
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_snapshot_on_its_way_ends_with_the_lease_of_its_session() {
    let world = World::start(
        "daemon::session_snapshots::leases::a_snapshot_on_its_way_ends_with_the_lease_of_its_session",
    )
    .await;
    let session = world.ready(json!({"lease": lease(3)})).await;
    // Unlike without a lease, a higher number alone gives nothing.
    for epoch in [2, 4] {
        let refused = session.refused(json!({"lease_epoch": epoch})).await;
        assert_eq!(refused, (409, "lease_lost".into()));
    }
    let held = world.hold_pushes();
    session.write("new.txt", "1");
    let (status, taken) = session.post(json!({"lease_epoch": 3, "wait": false})).await;
    assert_eq!(status, 202, "{taken}");
    let path = format!("{}/lease", session.path);
    let (status, answer) = world.ask("PUT", &path, Some(lease(4))).await;
    assert_eq!(status, 200, "{answer}");
    let state = session.settled(taken["id"].as_str().unwrap()).await;
    assert_eq!(
        (&state["state"], &state["failure"]["code"]),
        (&json!("failed"), &json!("lease_lost"))
    );
    held.release();
    let refused = session.refused(json!({"lease_epoch": 3})).await;
    assert_eq!(refused, (409, "lease_lost".into()));
    session.take(4, true).await;
    drop(session);
    world.finish().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_command_whose_lease_ends_during_its_push_is_not_done() {
    let world = World::start(
        "daemon::session_snapshots::leases::a_command_whose_lease_ends_during_its_push_is_not_done",
    )
    .await;
    let session = world.ready(json!({"push": true, "lease": lease(1)})).await;
    session.write("a", "work");
    let held = world.hold_pushes();
    let (began, hold) = (world.host.s.root().join("began"), held.0.display());
    let began_path = began.display();
    world.hook(&format!(
        "touch '{began_path}'; [ -p '{hold}' ] && read line < '{hold}'; exit 0"
    ));
    let id = session.path.rsplit('/').next().unwrap();
    let body = json!({"session_id": id, "lease_epoch": 1, "subcommand": "exec prompt",
        "args": ["--agent", "claude", "hi"]});
    let (status, command) = world.ask("POST", COMMANDS, Some(body)).await;
    assert_eq!(status, 202, "{command}");
    wait_for_async("its push began", Duration::from_secs(30), || async {
        began.exists().then_some(())
    })
    .await;
    let path = format!("{}/lease?epoch=1", session.path);
    let (status, released) = world.ask("DELETE", &path, None).await;
    assert_eq!(status, 200, "{released}");
    assert_eq!(released["stopping"], json!([command["id"]]));
    let path = format!("{COMMANDS}/{}", command["id"].as_str().unwrap());
    let ended = wait_for_async("it ended", Duration::from_secs(30), || async {
        let (_, value) = world.ask("GET", &path, None).await;
        (value["status"] != "running").then_some(value)
    })
    .await;
    assert_eq!(
        (&ended["status"], &ended["result"]["failure"]["code"]),
        (&json!("cancelled"), &json!("lease_released")),
        "{ended}"
    );
    assert_eq!(ended["result"]["pushed"], Value::Null, "{ended}");
    held.release();
    drop(session);
    world.finish().await;
}

/// Nobody renews the lease any more.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn what_is_on_its_way_to_the_remote_ends_when_the_lease_expires() {
    let world = World::start(
        "daemon::session_snapshots::leases::what_is_on_its_way_to_the_remote_ends_when_the_lease_expires",
    )
    .await;
    let short =
        |epoch: u64| json!({"owner": format!("owner-{epoch}"), "epoch": epoch, "ttl_ms": 2000});
    let snapshot = world.ready(json!({"lease": lease(1)})).await;
    let command = world.ready(json!({"push": true, "lease": lease(1)})).await;
    let held = world.hold_pushes();
    snapshot.write("new.txt", "1");
    let (status, taken) = snapshot
        .post(json!({"lease_epoch": 1, "wait": false}))
        .await;
    assert_eq!(status, 202, "{taken}");
    command.write("a", "work");
    let began = world.host.s.root().join("began");
    let hold = held.0.display();
    world.hook(&format!(
        "touch '{}'; [ -p '{hold}' ] && read line < '{hold}'; exit 0",
        began.display()
    ));
    let id = command.path.rsplit('/').next().unwrap();
    let body = json!({"session_id": id, "lease_epoch": 1, "subcommand": "exec prompt",
        "args": ["--agent", "claude", "hi"]});
    let (status, sent) = world.ask("POST", COMMANDS, Some(body)).await;
    assert_eq!(status, 202, "{sent}");
    wait_for_async("its push began", Duration::from_secs(30), || async {
        began.exists().then_some(())
    })
    .await;
    for session in [&snapshot, &command] {
        let path = format!("{}/lease", session.path);
        let (status, answer) = world.ask("PUT", &path, Some(short(1))).await;
        assert_eq!(status, 200, "{answer}");
    }
    let state = snapshot.settled(taken["id"].as_str().unwrap()).await;
    // A snapshot has one name for every way to lose the lease.
    assert_eq!(state["state"], "failed", "{state}");
    let code = state["failure"]["code"].as_str().unwrap().to_owned();
    assert!(
        ["lease_lost", "lease_expired"].contains(&code.as_str()),
        "{state}"
    );
    let path = format!("{COMMANDS}/{}", sent["id"].as_str().unwrap());
    let ended = wait_for_async("it ended", Duration::from_secs(30), || async {
        let (_, value) = world.ask("GET", &path, None).await;
        (value["status"] != "running").then_some(value)
    })
    .await;
    assert_eq!(
        (&ended["status"], &ended["result"]["failure"]["code"]),
        (&json!("cancelled"), &json!("lease_expired")),
        "{ended}"
    );
    assert_eq!(ended["result"]["pushed"], Value::Null, "{ended}");
    held.release();
    drop((snapshot, command));
    world.finish().await;
}
