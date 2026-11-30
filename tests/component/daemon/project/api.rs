//! The daemon project contract (WI 0045 §11.3–11.5): legacy payloads keep
//! Default semantics, HTTP project routes authorize per caller, and the
//! frontend socket negotiates projects and denies every observer mutation.
use crate::daemon::support::Api;
use crate::support;
use awman::data::frontend_protocol::*;
use awman::data::instance_snapshot::*;
use awman_test_support::fixtures::RepoBuilder;
use serde_json::{json, Value};
use std::time::Duration;

#[test]
fn legacy_payloads_without_project_fields_mean_default() {
    // A pre-project instance snapshot and tab decode as Default only.
    let snapshot: InstanceSnapshot = serde_json::from_value(json!({
        "instance_id": awman::data::ids::InstanceId::new(),
        "created_at": "2026-01-01T00:00:00Z",
        "annotations": {},
        "primary_frontend_kind": "tui",
        "frontends": [],
        "tabs": [],
        "active_tab_hint": null,
        "squad_health": "unknown",
        "pending_dialogs": [],
        "running_jobs": 0
    }))
    .unwrap();
    assert!(!snapshot.projects.sidebar_visible);
    assert_eq!(snapshot.projects.entries.len(), 1);
    assert_eq!(snapshot.projects.entries[0].id, None);
    // Old OpenTab options and Welcome frames still decode; new optional
    // fields are omitted when unused, so old peers never see them.
    let options: OpenTabOptions = serde_json::from_value(json!({
        "kind": "normal", "label": null, "annotations": {}, "startup": "ready"
    }))
    .unwrap();
    assert!(options.project.is_none());
    assert!(!serde_json::to_string(&options).unwrap().contains("project"));
    let welcome: EngineFrame = serde_json::from_value(json!({
        "type": "welcome", "frontend_id": awman::data::ids::FrontendId::new(),
        "instance_id": awman::data::ids::InstanceId::new(),
        "protocol": FRONTEND_SUBPROTOCOL, "build": "old", "role": "primary"
    }))
    .unwrap();
    assert!(
        matches!(welcome, EngineFrame::Welcome { capabilities, .. } if capabilities.is_empty())
    );
    // A legacy Hello (no capability field) is still the only Hello shape:
    // unknown fields stay refused, so a new frontend never adds them.
    let hello = json!({
        "type": "hello", "protocol": FRONTEND_SUBPROTOCOL, "build": "x", "kind": "web",
        "role": "primary", "annotations": {}, "term_size": {"cols": 80, "rows": 24},
        "view": null, "resume": null
    });
    assert!(serde_json::from_value::<FrontendFrame>(hello.clone()).is_ok());
    let mut extended = hello;
    extended["capabilities"] = json!(["projects"]);
    assert!(serde_json::from_value::<FrontendFrame>(extended).is_err());
    // Only list/validate are observer-safe.
    assert!(!ProjectRequest::List.is_mutation());
    assert!(ProjectRequest::Select { project_id: None }.is_mutation());
}

fn draft(repos: &[&std::path::Path]) -> Value {
    json!({
        "name": "Payments",
        "repos": repos.iter().map(|p| json!({"source": {"kind": "local", "path": p}})).collect::<Vec<_>>(),
        "primary": 0,
        "setup_source": "primaryRepo"
    })
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn http_project_routes_authorize_each_caller_and_report_stale_revisions() {
    let sandbox = support::sandbox(
        "daemon::project::api::http_project_routes_authorize_each_caller_and_report_stale_revisions",
    );
    let api_repo = RepoBuilder::new(&sandbox, "api").init();
    let web_repo = RepoBuilder::new(&sandbox, "web").init();
    let server = Api::start(&sandbox).await;
    let owner = server.serve_owner_on_private_address(&sandbox).await;
    let key = awman::command::daemon_api::keys::keys_create(&server.api, "projects").unwrap();
    sandbox.redact(&key.key);

    let (code, status) = server.get("/v1/status", Some(&key.key)).await;
    assert_eq!(code, 200);
    assert!(status.to_string().contains("\"projects\""), "{status}");

    // Validation returns issues without saving anything.
    let (code, body) = server
        .request_at(
            &owner.base,
            "POST",
            "/v1/projects/validate",
            None,
            None,
            Some(json!({"name": "", "repos": []})),
        )
        .await;
    assert_eq!(code, 200, "{body}");
    assert_eq!(body["ok"], false);
    assert!(body["issues"].as_array().unwrap().len() >= 2);
    let (_, list) = server
        .request_at(&owner.base, "GET", "/v1/projects", None, None, None)
        .await;
    assert_eq!(list["projects"], json!([]));

    // An API key may bind only its workdir allowlist (empty here).
    let (code, body) = server
        .request(
            "POST",
            "/v1/projects",
            Some(&key.key),
            None,
            Some(draft(&[api_repo.path()])),
        )
        .await;
    assert_eq!(code, 403, "{body}");
    assert_eq!(body["error"]["code"], "project_binding_unauthorized");

    // The owner creates a two-repo project; the refresh audit is opt-in and
    // only for project-owned setup.
    let mut with_audit = draft(&[api_repo.path(), web_repo.path()]);
    with_audit["run_audit"] = json!(true);
    let (code, body) = server
        .request_at(
            &owner.base,
            "POST",
            "/v1/projects",
            None,
            None,
            Some(with_audit),
        )
        .await;
    assert_eq!(code, 422, "{body}");
    assert_eq!(body["error"]["code"], "project_setup_not_project_owned");
    let (code, created) = server
        .request_at(
            &owner.base,
            "POST",
            "/v1/projects",
            None,
            None,
            Some(draft(&[api_repo.path(), web_repo.path()])),
        )
        .await;
    assert_eq!(code, 201, "{created}");
    assert_eq!(created["next"], json!(["first_tab"]));
    assert!(created.get("audit_command").is_none());
    let id = created["project"]["id"].as_str().unwrap().to_string();
    let revision = created["project"]["revision"].as_str().unwrap().to_string();
    assert_eq!(
        created["project"]["repos"][1]["guest_path"],
        "/workspace/repos/web"
    );

    // Security review M6: a key sees only projects inside its workdir
    // allowlist (empty here), so this one is not found for it; the owner
    // reads it. Approve/delete are owner-only.
    let (code, hidden) = server
        .get(&format!("/v1/projects/{id}"), Some(&key.key))
        .await;
    assert_eq!(code, 404, "{hidden}");
    let (_, listed) = server.get("/v1/projects", Some(&key.key)).await;
    assert_eq!(listed["projects"], json!([]), "{listed}");
    let (code, got) = server
        .request_at(
            &owner.base,
            "GET",
            &format!("/v1/projects/{id}"),
            None,
            None,
            None,
        )
        .await;
    assert_eq!(code, 200, "{got}");
    assert_eq!(got["status"]["state"], "ready");
    let (code, _) = server
        .request(
            "POST",
            &format!("/v1/projects/{id}/approve"),
            Some(&key.key),
            None,
            Some(json!({"revision": revision})),
        )
        .await;
    assert_eq!(code, 404);

    // Edits are revision-checked; a stale revision is a 409.
    let rename =
        |rev: &str| json!({"revision": rev, "edit": {"edit": "rename", "name": "Billing"}});
    let (code, edited) = server
        .request_at(
            &owner.base,
            "PATCH",
            &format!("/v1/projects/{id}"),
            None,
            None,
            Some(rename(&revision)),
        )
        .await;
    assert_eq!(code, 200, "{edited}");
    assert_eq!(edited["name"], "Billing");
    let (code, body) = server
        .request_at(
            &owner.base,
            "PATCH",
            &format!("/v1/projects/{id}"),
            None,
            None,
            Some(rename(&revision)),
        )
        .await;
    assert_eq!(code, 409, "{body}");
    assert_eq!(body["error"]["code"], "project_revision_conflict");
    let fresh = edited["revision"].as_str().unwrap();
    let (code, _) = server
        .request_at(
            &owner.base,
            "DELETE",
            &format!("/v1/projects/{id}?revision={fresh}"),
            None,
            None,
            None,
        )
        .await;
    assert_eq!(code, 204);
    assert!(api_repo.path().is_dir() && web_repo.path().is_dir());
    owner.stop().await;
    server.shutdown().await;
    sandbox.finish();
}

fn hello(
    sandbox: &awman_test_support::TestSandbox,
    kind: FrontendKindWire,
    role: FrontendRole,
) -> Hello {
    let env = support::env_snapshot(sandbox);
    Hello {
        protocol: FRONTEND_SUBPROTOCOL.to_string(),
        build: "test".into(),
        kind,
        role,
        annotations: awman::data::annotations::Annotations::new(),
        cwd: sandbox.work(),
        argv: vec!["awman".into()],
        env: env.to_hello_env(),
        launch_context: None,
        term_size: TermSize { cols: 80, rows: 24 },
        stdin_is_tty: false,
        stdout_is_tty: false,
        view: (role == FrontendRole::Secondary).then_some(ViewScope::All),
        resume: None,
    }
}

/// Frames that arrive within `wait`.
async fn drain(
    rx: &mut tokio::sync::mpsc::Receiver<EngineFrame>,
    wait: Duration,
) -> Vec<EngineFrame> {
    let mut frames = vec![];
    while let Ok(Some(frame)) = tokio::time::timeout(wait, rx.recv()).await {
        frames.push(frame);
    }
    frames
}
fn project_result(frames: &[EngineFrame], id: uuid::Uuid) -> Option<&ProjectResult> {
    frames.iter().find_map(|f| match f {
        EngineFrame::ProjectResult { request_id, result } if *request_id == id => Some(result),
        _ => None,
    })
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn socket_negotiates_projects_and_observers_cannot_mutate() {
    let sandbox = support::sandbox(
        "daemon::project::api::socket_negotiates_projects_and_observers_cannot_mutate",
    );
    let repo = RepoBuilder::new(&sandbox, "api").init();
    let server = Api::start(&sandbox).await;
    let host = server.api.runtime.engine_host();
    let instance = host.create_instance(Default::default()).unwrap();
    let (ptx, mut prx) = tokio::sync::mpsc::channel(256);
    let primary = host
        .attach_frontend(
            instance.clone(),
            hello(&sandbox, FrontendKindWire::Cli, FrontendRole::Primary),
            ptx,
        )
        .await
        .unwrap();
    let frames = drain(&mut prx, Duration::from_millis(500)).await;
    assert!(frames
        .iter()
        .any(|f| matches!(f, EngineFrame::Welcome { capabilities, .. }
        if capabilities.iter().any(|c| c == PROJECTS_CAPABILITY))));
    // Before acknowledging, a frontend sees only Default.
    assert!(frames
        .iter()
        .all(|f| !matches!(f, EngineFrame::Delta(InstanceDelta::Projects(_)))));

    let (otx, mut orx) = tokio::sync::mpsc::channel(256);
    let observer = host
        .attach_frontend(
            instance.clone(),
            hello(&sandbox, FrontendKindWire::Tui, FrontendRole::Secondary),
            otx,
        )
        .await
        .unwrap();
    drain(&mut orx, Duration::from_millis(300)).await;

    primary
        .handle(
            2,
            FrontendFrame::Capabilities {
                capabilities: vec![PROJECTS_CAPABILITY.into()],
            },
        )
        .await
        .unwrap();
    let frames = drain(&mut prx, Duration::from_millis(500)).await;
    assert!(
        frames.iter().any(|f| matches!(
            f,
            EngineFrame::Snapshot(_) | EngineFrame::SnapshotChunk { .. }
        )),
        "the acknowledgement is answered with a full snapshot"
    );

    let create = ProjectRequest::Create {
        draft: ProjectDraftWire {
            name: "Payments".into(),
            repos: vec![RepoDraftWire {
                slug: None,
                source: RepoDraftSourceWire::Local {
                    path: repo.path().to_path_buf(),
                },
                mount_scope: None,
            }],
            primary: 0,
            setup_source: awman::data::project::SetupSource::PrimaryRepo,
            default_agent: None,
        },
    };
    // The observer may list but never create, select or open project tabs.
    observer
        .handle(
            2,
            FrontendFrame::Capabilities {
                capabilities: vec![PROJECTS_CAPABILITY.into()],
            },
        )
        .await
        .unwrap();
    drain(&mut orx, Duration::from_millis(300)).await;
    let (denied, listed) = (uuid::Uuid::new_v4(), uuid::Uuid::new_v4());
    observer
        .handle(
            3,
            FrontendFrame::Project {
                request_id: denied,
                request: create.clone(),
            },
        )
        .await
        .unwrap();
    observer
        .handle(
            4,
            FrontendFrame::Project {
                request_id: listed,
                request: ProjectRequest::List,
            },
        )
        .await
        .unwrap();
    let frames = drain(&mut orx, Duration::from_millis(500)).await;
    match project_result(&frames, denied) {
        Some(ProjectResult::Error { code, .. }) => assert_eq!(code, "project_observer_forbidden"),
        other => panic!("observer mutation must be refused: {other:?}"),
    }
    assert!(matches!(
        project_result(&frames, listed),
        Some(ProjectResult::Ok { .. })
    ));

    // The primary creates; project-aware frontends get the new projection.
    let created = uuid::Uuid::new_v4();
    primary
        .handle(
            3,
            FrontendFrame::Project {
                request_id: created,
                request: create,
            },
        )
        .await
        .unwrap();
    let frames = drain(&mut prx, Duration::from_millis(800)).await;
    let project_id = match project_result(&frames, created) {
        Some(ProjectResult::Ok {
            response: ProjectResponse::Project { project, next },
        }) => {
            assert_eq!(next, &vec![ProjectNextStep::FirstTab]);
            project.id
        }
        other => panic!("create failed: {other:?}"),
    };
    let projection = frames.iter().rev().find_map(|f| match f {
        EngineFrame::Delta(InstanceDelta::Projects(p)) => Some(p.clone()),
        _ => None,
    });
    let projection = projection.expect("a projection delta follows a successful create");
    assert!(projection.sidebar_visible);
    assert_eq!(
        projection.selected,
        Some(project_id),
        "creation selects the new project"
    );
    let observed = drain(&mut orx, Duration::from_millis(300)).await;
    assert!(observed
        .iter()
        .any(|f| matches!(f, EngineFrame::Delta(InstanceDelta::Projects(_)))));
    // A secondary cannot open a project tab either.
    observer
        .handle(
            5,
            FrontendFrame::OpenTab {
                dir: Default::default(),
                options: OpenTabOptions {
                    project: Some(OpenTabProject {
                        project_id,
                        primary: None,
                        subdir: None,
                    }),
                    ..Default::default()
                },
            },
        )
        .await
        .unwrap();
    let frames = drain(&mut orx, Duration::from_millis(300)).await;
    assert!(frames
        .iter()
        .any(|f| matches!(f, EngineFrame::Notice { text, .. } if text.contains("observers"))));
    assert!(frames
        .iter()
        .all(|f| !matches!(f, EngineFrame::Delta(InstanceDelta::TabOpened(_)))));
    drop(observer);
    drop(primary);
    server.shutdown().await;
    sandbox.finish();
}

/// An API-key frontend socket is never the local owner (security review H1):
/// a primary it starts cannot create, approve or delete projects, and its
/// project frames are refused even on an instance the owner started.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn api_key_frontends_never_get_local_owner_project_authority() {
    let sandbox = support::sandbox(
        "daemon::project::api::api_key_frontends_never_get_local_owner_project_authority",
    );
    let repo = RepoBuilder::new(&sandbox, "api").init();
    let server = Api::start(&sandbox).await;
    let host = server.api.runtime.engine_host();
    let draft = ProjectDraftWire {
        name: "Payments".into(),
        repos: vec![RepoDraftWire {
            slug: None,
            source: RepoDraftSourceWire::Local {
                path: repo.path().to_path_buf(),
            },
            mount_scope: None,
        }],
        primary: 0,
        setup_source: awman::data::project::SetupSource::PrimaryRepo,
        default_agent: None,
    };

    // The owner creates a project on its own instance.
    let owned = host.create_instance(Default::default()).unwrap();
    let (otx, mut orx) = tokio::sync::mpsc::channel(256);
    let owner = host
        .attach_frontend(
            owned.clone(),
            hello(&sandbox, FrontendKindWire::Cli, FrontendRole::Primary),
            otx,
        )
        .await
        .unwrap();
    owner
        .handle(
            2,
            FrontendFrame::Capabilities {
                capabilities: vec![PROJECTS_CAPABILITY.into()],
            },
        )
        .await
        .unwrap();
    drain(&mut orx, Duration::from_millis(300)).await;
    let created = uuid::Uuid::new_v4();
    owner
        .handle(
            3,
            FrontendFrame::Project {
                request_id: created,
                request: ProjectRequest::Create {
                    draft: draft.clone(),
                },
            },
        )
        .await
        .unwrap();
    let frames = drain(&mut orx, Duration::from_millis(800)).await;
    let project = match project_result(&frames, created) {
        Some(ProjectResult::Ok {
            response: ProjectResponse::Project { project, .. },
        }) => project.clone(),
        other => panic!("owner create failed: {other:?}"),
    };
    drop(owner);

    // An API-key primary on a fresh instance.
    let keyed = host.create_instance(Default::default()).unwrap();
    let (ktx, mut krx) = tokio::sync::mpsc::channel(256);
    let api = host
        .attach_frontend_for(
            keyed,
            hello(&sandbox, FrontendKindWire::Cli, FrontendRole::Primary),
            ktx,
            None,
            true,
        )
        .await
        .unwrap();
    api.handle(
        2,
        FrontendFrame::Capabilities {
            capabilities: vec![PROJECTS_CAPABILITY.into()],
        },
    )
    .await
    .unwrap();
    drain(&mut krx, Duration::from_millis(300)).await;
    let requests = [
        ProjectRequest::Create { draft },
        ProjectRequest::Approve {
            project_id: project.id,
            revision: project.revision.clone(),
        },
        ProjectRequest::Delete {
            project_id: project.id,
            revision: project.revision.clone(),
        },
    ];
    for (seq, request) in requests.into_iter().enumerate() {
        let id = uuid::Uuid::new_v4();
        let name = request.name();
        api.handle(
            3 + seq as u64,
            FrontendFrame::Project {
                request_id: id,
                request,
            },
        )
        .await
        .unwrap();
        let frames = drain(&mut krx, Duration::from_millis(500)).await;
        match project_result(&frames, id) {
            Some(ProjectResult::Error { code, .. }) => {
                assert_eq!(code, "project_binding_unauthorized", "{name}")
            }
            other => panic!("API-key {name} must be refused: {other:?}"),
        }
    }
    // Nor may it open a tab in the owner's project.
    api.handle(
        10,
        FrontendFrame::OpenTab {
            dir: Default::default(),
            options: OpenTabOptions {
                project: Some(OpenTabProject {
                    project_id: project.id,
                    primary: None,
                    subdir: None,
                }),
                ..Default::default()
            },
        },
    )
    .await
    .unwrap();
    let frames = drain(&mut krx, Duration::from_millis(300)).await;
    assert!(frames
        .iter()
        .all(|f| !matches!(f, EngineFrame::Delta(InstanceDelta::TabOpened(_)))));
    // The project is untouched.
    let store =
        awman::data::project::ProjectStore::from_env(&support::env_snapshot(&sandbox)).unwrap();
    assert!(store.find(project.id).is_ok());
    drop(api);
    server.shutdown().await;
    sandbox.finish();
}
