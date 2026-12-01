//! Crash recovery behind the daemon's project routes (WI 0118).
//! Sandboxes are named `daemon::project::lease_reconcile::<test name>`.
use crate::daemon::support::Api;
use crate::support;
use awman::data::project::{ProjectUseOwner, ProjectUseRecord};
use awman_test_support::fixtures::RepoBuilder;
use serde_json::json;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn owner_delete_recovers_a_crash_after_startup_and_keeps_a_surviving_container() {
    let mut sandbox = support::sandbox(
        "daemon::project::lease_reconcile::owner_delete_recovers_a_crash_after_startup_and_keeps_a_surviving_container",
    );
    sandbox.env_mut().set("AWMAN_TEST_DOCKER", "1");
    let repo = RepoBuilder::new(&sandbox, "api").init();
    let mut fake = None;
    let server = Api::with_docker(&sandbox, json!({}), |docker| {
        docker.on(&["ps"]).stdout("still-here\n");
        docker.on(&["info"]).stdout("daemon-a\n");
        fake = Some(docker.clone());
    })
    .await;
    let docker = fake.unwrap();
    let owner = server.serve_owner_on_private_address(&sandbox).await;
    let draft = json!({
        "name": "Shop",
        "repos": [{"source": {"kind": "local", "path": repo.path()}}],
        "primary": 0,
        "setup_source": "primaryRepo"
    });
    let (code, created) = server
        .request_at(&owner.base, "POST", "/v1/projects", None, None, Some(draft))
        .await;
    assert_eq!(code, 201, "{created}");
    let id = created["project"]["id"].as_str().unwrap().to_string();
    let revision = created["project"]["revision"].as_str().unwrap().to_string();

    // A process that crashed after the daemon had already started.
    let record = ProjectUseRecord {
        version: 1,
        id: uuid::Uuid::new_v4(),
        project_id: id.parse().unwrap(),
        owner: ProjectUseOwner::Session(awman::data::session::SessionId::new()),
        runtime: Some("docker:daemon-a".into()),
    };
    let marker = sandbox
        .awman_home()
        .join("project-leases")
        .join(&id)
        .join(format!("{}.json", record.id));
    awman::data::fs::private_files::write_private_json_atomic(&marker, &record, || Ok(())).unwrap();

    let path = format!("/v1/projects/{id}?revision={revision}");
    let (code, refused) = server
        .request_at(&owner.base, "DELETE", &path, None, None, None)
        .await;
    assert!(code >= 400, "{code} {refused}");
    assert!(marker.exists(), "a surviving container keeps the marker");
    assert!(
        docker.calls().iter().any(|c| c.argv[0] == "ps"),
        "the daemon asked the runtime"
    );

    docker.on(&["ps"]).stdout("");
    let (code, deleted) = server
        .request_at(&owner.base, "DELETE", &path, None, None, None)
        .await;
    assert!(code < 300, "{code} {deleted}");
    assert!(!marker.exists());
    assert!(repo.path().exists(), "bound repositories remain");
    owner.stop().await;
    server.shutdown().await;
}
