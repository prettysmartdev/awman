//! Workspace snapshots of sessions over the daemon's API: creating a session
//! with them, taking one, and starting another session from it.
#![cfg(unix)]
use super::session_git_auth::{sandbox, start};
use awman::command::daemon_api::keys;
use awman::data::workspace_snapshot::{SnapshotId, SnapshotKey};
use serde_json::{json, Value};

const SESSIONS: &str = "/v1/worker/sessions";

fn id_of(key: &str, epoch: u64) -> String {
    let id = SnapshotId::new(SnapshotKey::new(key), epoch, 1, &"a".repeat(40)).unwrap();
    id.to_string()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_session_names_its_snapshots_when_it_is_created() {
    let s = sandbox("daemon::session_snapshots::a_session_names_its_snapshots_when_it_is_created");
    let server = start(&s).await;
    let owner = server.serve_owner_on_private_address(&s).await;
    let create = |body: Value| {
        let mut full = json!({"session_type": "remote", "branch": "work/42",
            "repo_url": "http://127.0.0.1:9/r.git"});
        super::support::merge(&mut full, body);
        server.request_at(&owner.base, "POST", SESSIONS, None, None, Some(full))
    };
    let from = id_of("thread-42", 3);
    for (body, code) in [
        (json!({"snapshots": {"key": ""}}), "snapshot_invalid"),
        (
            json!({"snapshots": {"key": "k".repeat(201)}}),
            "snapshot_invalid",
        ),
        (
            json!({"snapshots": {"key": "k", "from": "x"}}),
            "snapshot_invalid",
        ),
        (
            json!({"snapshots": {"key": "k", "from": from}, "base_ref": "main"}),
            "snapshot_invalid",
        ),
        (
            json!({"snapshots": {"key": "k", "from": from}, "merge_refs": ["x"]}),
            "snapshot_invalid",
        ),
        (
            json!({"session_type": "local", "snapshots": {"key": "k"}}),
            "session_field_remote_only",
        ),
    ] {
        let (status, answer) = create(body.clone()).await;
        assert_eq!((status, &answer["code"]), (400, &json!(code)), "{body}");
    }
    let foreign = from.replace("git-refs.1", "s3.1");
    let (status, answer) = create(json!({"snapshots": {"key": "k", "from": foreign}})).await;
    let code = &answer["code"];
    assert_eq!((status, code), (409, &json!("snapshot_method_unavailable")));

    // The record shows it as it was sent. 200 characters are allowed.
    for sent in [
        json!({"key": "ä".repeat(200)}),
        json!({"key": "thread-42", "from": from}),
    ] {
        let (status, created) = create(json!({"snapshots": sent})).await;
        assert_eq!(status, 201, "{created}");
        assert_eq!(created["snapshots"], sent);
        let path = format!("{SESSIONS}/{}", created["id"].as_str().unwrap());
        let (_, record) = server
            .request_at(&owner.base, "GET", &path, None, None, None)
            .await;
        assert_eq!(record["snapshots"], sent);
    }
    let (_, plain) = create(json!({})).await;
    assert_eq!(plain.get("snapshots"), None);

    // Only for the local owner, even with a key that may create sessions.
    let key = keys::keys_create(&server.api, "worker").unwrap().key;
    s.redact(&key);
    let body = json!({"session_type": "remote", "repo_url": "http://127.0.0.1:9/r.git",
        "snapshots": {"key": "k"}});
    let (status, answer) = server
        .request_at(&server.base, "POST", SESSIONS, Some(&key), None, Some(body))
        .await;
    assert_eq!((status, &answer["code"]), (403, &json!("forbidden")));
    owner.stop().await;
    server.shutdown().await;
}
