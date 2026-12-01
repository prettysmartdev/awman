//! Project editor and approval-review HTTP routes and caller authority (WI 0118).
//!
//! Sandboxes are named `daemon::project::editor_api::<test name>`.
use crate::daemon::support::Api;
use crate::support;
use awman_test_support::fixtures::RepoBuilder;
use serde_json::{json, Value};

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn editor_routes_preview_and_save_one_candidate_and_owner_only_routes_stay_local() {
    let sandbox = support::sandbox(
        "daemon::project::editor_api::editor_routes_preview_and_save_one_candidate_and_owner_only_routes_stay_local",
    );
    let api_repo = RepoBuilder::new(&sandbox, "api").init();
    let web_repo = RepoBuilder::new(&sandbox, "web").init();
    let server = Api::start(&sandbox).await;
    let owner = server.serve_owner_on_private_address(&sandbox).await;
    let key = awman::command::daemon_api::keys::keys_create(&server.api, "projects").unwrap();
    sandbox.redact(&key.key);
    let owner_call = |method: &'static str, path: String, body: Option<Value>| {
        let server = &server;
        let base = owner.base.clone();
        async move {
            server
                .request_at(&base, method, &path, None, None, body)
                .await
        }
    };

    let bound: Vec<Value> = [api_repo.path(), web_repo.path()]
        .iter()
        .map(|p| json!({"source": {"kind": "local", "path": p}}))
        .collect();
    let draft = json!({
        "name": "Shop",
        "repos": bound,
        "primary": 0,
        "setup_source": "primaryRepo"
    });
    let (code, created) = owner_call("POST", "/v1/projects".into(), Some(draft)).await;
    assert_eq!(code, 201, "{created}");
    let id = created["project"]["id"].as_str().unwrap().to_string();

    // The owner opens the editor: baseline, config with provenance, actions.
    let (code, baseline) = owner_call("GET", format!("/v1/projects/{id}/editor"), None).await;
    assert_eq!(code, 200, "{baseline}");
    let revision = baseline["revision"].as_str().unwrap().to_string();
    assert!(baseline["config"]
        .as_array()
        .unwrap()
        .iter()
        .all(|c| c["provenance"].is_string()));
    let actions: Vec<&str> = baseline["actions"]["actions"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|a| a.get("unavailable").is_none())
        .map(|a| a["action"].as_str().unwrap())
        .collect();
    assert_eq!(
        actions,
        ["open_editor", "edit_metadata", "edit_config", "delete"]
    );

    let repos: Vec<Value> = baseline["repos"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| json!({"kind": "existing", "id": r["id"]}))
        .collect();
    let candidate = |rev: &str, name: &str| {
        json!({
            "opening_revision": rev,
            "metadata": {
                "name": name,
                "repos": repos,
                "primary": {"kind": "existing", "value": baseline["primary"]},
                "setup_source": "primaryRepo"
            },
            "config": [{"op": "set", "key": "agents.default", "value": "codex"}]
        })
    };
    let (code, preview) = owner_call(
        "POST",
        format!("/v1/projects/{id}/editor/preview"),
        Some(candidate(&revision, "Store")),
    )
    .await;
    assert_eq!(code, 200, "{preview}");
    assert_eq!(preview["ok"], true, "{preview}");
    let (code, saved) = owner_call(
        "POST",
        format!("/v1/projects/{id}/editor/save"),
        Some(candidate(&revision, "Store")),
    )
    .await;
    assert_eq!(code, 200, "{saved}");
    assert_eq!(saved["outcome"], "saved", "{saved}");
    // A stale revision is a correctable refusal with a fresh baseline.
    let (code, stale) = owner_call(
        "POST",
        format!("/v1/projects/{id}/editor/save"),
        Some(candidate(&revision, "Again")),
    )
    .await;
    assert_eq!(code, 200, "{stale}");
    assert_eq!(stale["outcome"], "refused");
    assert_eq!(stale["issues"][0]["code"], "project_revision_conflict");
    assert_eq!(stale["baseline"]["name"], "Store");

    // The owner's approval review of an approved project: nothing changed.
    let (code, review) = owner_call("GET", format!("/v1/projects/{id}/approval"), None).await;
    assert_eq!(code, 200, "{review}");
    assert_eq!(review["baseline"], "recorded");
    assert_eq!(review["changes"], json!([]));

    // An API key never reaches the local-only review route and sees no
    // project outside its (empty) workdir allowlist.
    let (code, _) = server
        .get(&format!("/v1/projects/{id}/approval"), Some(&key.key))
        .await;
    assert_eq!(code, 404);
    let (code, _) = server
        .get(&format!("/v1/projects/{id}/editor"), Some(&key.key))
        .await;
    assert_eq!(code, 404);
    let (code, body) = server
        .request(
            "POST",
            &format!("/v1/projects/{id}/editor/save"),
            Some(&key.key),
            None,
            Some(candidate(&revision, "Key")),
        )
        .await;
    assert_ne!(code, 200, "{body}");
    owner.stop().await;
    server.shutdown().await;
    sandbox.finish();
}
