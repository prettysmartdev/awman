//! The TUI's project request boundary, on both instance backends.
use super::{Backend, BackendKind};
use crate::support;
use awman::command::dispatch::{catalogue::CommandCatalogue, Engines};
use awman::command::instance::{
    backend::InstanceBackend,
    frontend::PlainPresentation,
    local::LocalInstanceBackend,
    remote::{RemoteInstanceBackend, RemoteOpen},
    InstanceParts,
};
use awman::data::frontend_protocol::*;
use awman::data::project::{CandidateConfigChange, ProjectBatchSave, SetupSource};
use awman::data::session_manager::SessionManager;
use awman_test_support::fixtures::RepoBuilder;
use serde_json::json;
use std::sync::Arc;

pub async fn journey(kind: BackendKind, id: &'static str) {
    let s = support::sandbox(id);
    let repo = RepoBuilder::new(&s, "editor").init();
    let service = Backend::start(kind, &s).await;
    let env = support::env_snapshot(&s);
    let backend: Arc<dyn InstanceBackend> = match kind {
        BackendKind::Builtin => {
            let source = env.clone();
            LocalInstanceBackend::open(InstanceParts {
                catalogue: CommandCatalogue::get(),
                engines: Engines::for_env(env.clone()).unwrap(),
                session_manager: Arc::new(SessionManager::in_memory(env.clone())),
                runtime: tokio::runtime::Handle::current(),
                env: Arc::new(move || source.clone()),
                presentation: Arc::new(PlainPresentation),
            })
        }
        BackendKind::Daemon => {
            let paths = awman::data::fs::DataPaths::from_env(&env).unwrap().daemon();
            let endpoint = awman::engine::remote::local::discover(&paths)
                .unwrap()
                .unwrap();
            let hello = Hello {
                access: Default::default(),
                protocol: FRONTEND_SUBPROTOCOL.into(),
                build: "test".into(),
                kind: FrontendKindWire::Tui,
                role: FrontendRole::Primary,
                annotations: Default::default(),
                cwd: repo.path().to_path_buf(),
                argv: vec!["awman".into()],
                env: HelloEnv::from_pairs(s.env().iter().map(|(k, v)| {
                    (
                        k.to_string_lossy().into_owned(),
                        v.to_string_lossy().into_owned(),
                    )
                })),
                term_size: TermSize { cols: 80, rows: 24 },
                stdin_is_tty: false,
                stdout_is_tty: false,
                view: None,
                resume: None,
            };
            RemoteInstanceBackend::connect(RemoteOpen::primary(
                &endpoint,
                hello,
                env.clone(),
                CommandCatalogue::get(),
            ))
            .await
            .unwrap()
        }
    };
    let result = backend.project_request(ProjectRequest::Create {
        draft: ProjectDraftWire {
            name: "Editor".into(),
            repos: vec![RepoDraftWire {
                slug: Some("editor".into()),
                source: RepoDraftSourceWire::Local {
                    path: repo.path().to_path_buf(),
                },
                mount_scope: None,
            }],
            primary: 0,
            setup_source: SetupSource::PrimaryRepo,
            default_agent: None,
        },
    });
    let project_id = match result {
        ProjectResult::Ok {
            response: ProjectResponse::Project { project, .. },
        } => project.id,
        other => panic!("create: {other:?}"),
    };
    assert!(matches!(
        backend.project_request(ProjectRequest::Select {
            project_id: Some(project_id)
        }),
        ProjectResult::Ok {
            response: ProjectResponse::Selected { .. }
        }
    ));
    let open = || match backend.project_request(ProjectRequest::EditorOpen { project_id }) {
        ProjectResult::Ok {
            response: ProjectResponse::Editor { baseline },
        } => *baseline,
        other => panic!("open: {other:?}"),
    };
    let baseline = open();
    assert!(baseline
        .config
        .iter()
        .any(|r| r.key == "agents.flags" && r.meta.capabilities.add_member));
    let mut candidate = awman::command::project::editor::candidate_from_baseline(&baseline);
    for (key, value) in [
        ("agents.flags.custom", json!(["--path", "a,b"])),
        (
            "workflows.dynamic.agentsToModels.custom",
            json!(["model-a"]),
        ),
        (
            "workflows.dynamic.guidance",
            json!(["Plan, then implement", "null"]),
        ),
    ] {
        candidate.config.push(CandidateConfigChange::Set {
            key: key.into(),
            value,
        });
    }
    let before =
        std::fs::read(std::path::Path::new(&baseline.project_dir).join("config.json")).unwrap();
    let preview = backend.project_request(ProjectRequest::EditorPreview {
        project_id,
        candidate: candidate.clone(),
    });
    assert!(
        matches!(preview, ProjectResult::Ok { response: ProjectResponse::EditorPreview { preview } } if preview.ok),
        "preview failed"
    );
    assert_eq!(
        before,
        std::fs::read(std::path::Path::new(&baseline.project_dir).join("config.json")).unwrap()
    );
    let saved = backend.project_request(ProjectRequest::EditorSave {
        project_id,
        candidate,
    });
    assert!(
        matches!(
            saved,
            ProjectResult::Ok {
                response: ProjectResponse::EditorSave {
                    result: ProjectBatchSave::Saved { .. }
                }
            }
        ),
        "save: {saved:?}"
    );
    let reopened = open();
    for (key, expected) in [
        ("agents.flags.custom", json!(["--path", "a,b"])),
        (
            "workflows.dynamic.guidance",
            json!(["Plan, then implement", "null"]),
        ),
    ] {
        assert_eq!(
            reopened
                .config
                .iter()
                .find(|r| r.key == key)
                .unwrap()
                .project_value,
            Some(expected)
        );
    }
    drop(backend);
    service.shutdown().await;
    s.finish();
}
