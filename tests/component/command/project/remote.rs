use awman::{
    data::project::*,
    engine::remote::{RemoteClient, StartSessionRequest},
};
use wiremock::{matchers, Mock, MockServer, ResponseTemplate};
fn reference() -> ProjectLaunchRef {
    ProjectLaunchRef {
        project_id: ProjectId::new(),
        primary: RepoBindingId::new(),
        subdir: None,
        bindings: vec![RepoBindingId::new()],
        setup_source: SetupSource::Project,
        admission_token: Some(uuid::Uuid::new_v4().to_string()),
    }
}
#[tokio::test]
async fn old_target_refuses_named_launch_before_session_submission() {
    let s = crate::support::sandbox(
        "command::project::remote::old_target_refuses_named_launch_before_session_submission",
    );
    let server = MockServer::builder()
        .listener(s.ports().tcp_listener())
        .start()
        .await;
    Mock::given(matchers::path("/v1/status"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(serde_json::json!({"capabilities":[]})),
        )
        .mount(&server)
        .await;
    let client = RemoteClient::new(&server.uri(), None).unwrap();
    let error = client
        .start_session(&StartSessionRequest {
            session_type: "local".into(),
            project: Some(reference()),
            ..Default::default()
        })
        .await
        .unwrap_err();
    assert!(
        error.to_string().contains("project_remote_missing"),
        "{error}"
    );
    assert!(server
        .received_requests()
        .await
        .unwrap()
        .iter()
        .all(|r| r.method == "GET"));
}
#[tokio::test]
async fn client_local_paths_are_rejected_before_any_remote_request() {
    let s = crate::support::sandbox(
        "command::project::remote::client_local_paths_are_rejected_before_any_remote_request",
    );
    let server = MockServer::builder()
        .listener(s.ports().tcp_listener())
        .start()
        .await;
    let client = RemoteClient::new(&server.uri(), None).unwrap();
    let error = client
        .start_session(&StartSessionRequest {
            session_type: "local".into(),
            project: Some(reference()),
            workdir: Some(s.work().display().to_string()),
            ..Default::default()
        })
        .await
        .unwrap_err();
    assert!(error.to_string().contains("client-local"), "{error}");
    assert!(server.received_requests().await.unwrap().is_empty());
}
#[tokio::test]
async fn legacy_remote_payload_omits_project_and_retains_the_existing_route() {
    let s=crate::support::sandbox("command::project::remote::legacy_remote_payload_omits_project_and_retains_the_existing_route");
    let server = MockServer::builder()
        .listener(s.ports().tcp_listener())
        .start()
        .await;
    Mock::given(matchers::method("POST"))
        .and(matchers::path("/v1/worker/sessions"))
        .respond_with(
            ResponseTemplate::new(201).set_body_json(serde_json::json!({"id":"sess_legacy"})),
        )
        .mount(&server)
        .await;
    let client = RemoteClient::new(&server.uri(), None).unwrap();
    assert_eq!(
        client
            .start_session(&StartSessionRequest {
                session_type: "local".into(),
                workdir: Some("/authorized/target/repo".into()),
                ..Default::default()
            })
            .await
            .unwrap()
            .session_id,
        "sess_legacy"
    );
    let requests = server.received_requests().await.unwrap();
    assert_eq!(requests.len(), 1);
    assert!(requests[0]
        .body_json::<serde_json::Value>()
        .unwrap()
        .get("project")
        .is_none());
}
#[tokio::test]
async fn missing_target_admission_endpoint_never_falls_back_to_default() {
    let s = crate::support::sandbox(
        "command::project::remote::missing_target_admission_endpoint_never_falls_back_to_default",
    );
    let server = MockServer::builder()
        .listener(s.ports().tcp_listener())
        .start()
        .await;
    Mock::given(matchers::path("/v1/status"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(serde_json::json!({"capabilities":["projects"]})),
        )
        .mount(&server)
        .await;
    let client = RemoteClient::new(&server.uri(), None).unwrap();
    let mut intent = reference();
    intent.admission_token = None;
    let cmd = awman::engine::remote::client::ExecArg::Prompt(Some("task".into())).into_request(&[]);
    assert!(client.admit_project(&intent, &cmd).await.is_err());
    let requests = server.received_requests().await.unwrap();
    assert!(requests.iter().all(|r| !r.url.path().contains("worker/")));
    assert!(requests
        .iter()
        .all(|r| !String::from_utf8_lossy(&r.body).contains(s.root().to_str().unwrap())));
}

#[tokio::test]
async fn project_enqueue_carries_only_token_and_intent_and_redacts_remote_errors() {
    let s = crate::support::sandbox("command::project::remote::project_enqueue_carries_only_token_and_intent_and_redacts_remote_errors");
    let server = MockServer::builder()
        .listener(s.ports().tcp_listener())
        .start()
        .await;
    let mut project = reference();
    let token = awman::data::project::admission::AdmissionToken::from_entropy([22; 32]).expose();
    s.redact(&token);
    project.admission_token = Some(token.clone());
    Mock::given(matchers::method("POST"))
        .and(matchers::path(format!(
            "/v1/projects/{}/admissions",
            project.project_id
        )))
        // A hostile or broken target must not get its echoed bearer into errors.
        .respond_with(
            ResponseTemplate::new(400).set_body_json(serde_json::json!({"message":token})),
        )
        .mount(&server)
        .await;
    let client = RemoteClient::new(&server.uri(), None).unwrap();
    let cmd = awman::engine::remote::client::ExecArg::Prompt(Some("task".into())).into_request(&[]);
    let error = client
        .submit_project_command("target-session", &cmd, &project)
        .await
        .unwrap_err();
    assert!(!error.to_string().contains(&token));
    let requests = server.received_requests().await.unwrap();
    assert_eq!(requests.len(), 1);
    assert_eq!(
        requests[0].body_json::<serde_json::Value>().unwrap(),
        serde_json::json!({"admission_token":token,"session_id":"target-session","prompt":"task"})
    );
}
