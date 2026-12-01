//! Exercise the registered authenticated HTTP seam with the production daemon.
use crate::daemon::support::Api;
use serde_json::json;
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn admission_route_rejects_missing_auth_paths_and_unadopted_keys() {
    let s = crate::support::sandbox(
        "daemon::project::admission::admission_route_rejects_missing_auth_paths_and_unadopted_keys",
    );
    let server = Api::with_config(&s, json!({"daemon":{"features":{"worker":{"enabled":true}},"network":{"listeners":{"component":{"features":["engine","worker"]}}}}})).await;
    let owner = server.serve_owner_on_private_address(&s).await;
    let key = awman::command::daemon_api::keys::keys_create(&server.api, "admissions").unwrap();
    s.redact(&key.key);
    let path = format!("/v1/projects/{}/admissions", uuid::Uuid::new_v4());
    let (status, _) = server
        .request_at(&server.base, "POST", &path, None, None, Some(json!({})))
        .await;
    assert_eq!(status, 401);
    let (status, body) = server
        .request_at(
            &server.base,
            "POST",
            &path,
            Some(&key.key),
            None,
            Some(json!({})),
        )
        .await;
    assert_eq!(status, 400, "{body}");
    assert!(
        body.to_string()
            .contains("project_admission_adoption_required"),
        "{body}"
    );
    let (status, _) = server
        .request_at(
            &owner.base,
            "POST",
            &path,
            None,
            None,
            Some(json!({"workdir":"/etc"})),
        )
        .await;
    assert_eq!(status, 400);
    owner.stop().await;
    server.shutdown().await;
}

#[cfg(not(windows))]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn owner_http_issue_and_revoke_use_the_private_target_journal() {
    let mut s = crate::support::sandbox(
        "daemon::project::admission::owner_http_issue_and_revoke_use_the_private_target_journal",
    );
    // The runtime's fake-executable fence requires its resolved executable to
    // be inside the private temporary root, which includes sandbox/bin.
    let private_root = s.root().to_path_buf();
    s.env_mut().set("TMPDIR", private_root);
    let repo = awman_test_support::fixtures::RepoBuilder::new(&s, "repo")
        .file("Dockerfile.dev", "FROM scratch\n")
        .init();
    let config = json!({"agents":{"default":"codex","auth":{"mode":"none"}},"daemon":{"features":{"worker":{"enabled":true,"push":{"workDirs":{"allow":[repo.path()]}}}}}});
    let server = Api::with_docker(&s, config, |docker| {
        docker.on(&["image", "inspect"]).stdout(&json!([{"Id":format!("sha256:{}", "a".repeat(64)),"RepoTags":[],"Size":100,"Config":{"Labels":{}}}]).to_string()).exit(0);
    }).await;
    let owner = server.serve_owner_on_private_address(&s).await;
    let (status, created) = server.request_at(&owner.base, "POST", "/v1/projects", None, None,
        Some(json!({"name":"Admitted","repos":[{"source":{"kind":"local","path":repo.path()}}],"primary":0,"setup_source":"primaryRepo"}))).await;
    assert_eq!(status, 201, "{created}");
    let path = format!(
        "/v1/projects/{}/admissions",
        created["project"]["id"].as_str().unwrap()
    );
    let (status, admitted) = server
        .request_at(
            &owner.base,
            "POST",
            &path,
            None,
            None,
            Some(json!({"agents":["codex"]})),
        )
        .await;
    assert_eq!(status, 201, "{admitted}");
    let token = admitted["admission_token"].as_str().unwrap();
    s.redact(token);
    assert!(token.starts_with("awpa_"));
    let (status, _) = server
        .request_at(
            &owner.base,
            "POST",
            &path,
            None,
            None,
            Some(json!({"revoke_run":admitted["run_id"]})),
        )
        .await;
    assert_eq!(status, 200);
    let (status, refused) = server
        .request_at(
            &owner.base,
            "POST",
            &path,
            None,
            None,
            Some(json!({"admission_token":token,"session_id":"unknown","prompt":"task"})),
        )
        .await;
    assert_eq!(status, 400, "{refused}");
    assert!(
        refused.to_string().contains("project_admission_revoked"),
        "{refused}"
    );
    assert!(!refused.to_string().contains(token));
    owner.stop().await;
    server.shutdown().await;
}
