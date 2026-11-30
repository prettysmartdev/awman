use awman::data::{
    config::daemon::Interaction,
    fs::api_db::SqliteSessionStore,
    project::*,
    worker::{job_store::JobStore, *},
};
use std::sync::Arc;
fn spec() -> JobSpec {
    JobSpec {
        command: vec!["exec".into(), "prompt".into()],
        args: vec!["task".into()],
        interaction: Interaction::Headless,
        workspace: JobWorkspace::Local {
            workdir: "/target/repo".into(),
        },
    }
}
#[test]
fn legacy_job_wire_and_store_keep_default_semantics() {
    let s = crate::support::sandbox(
        "daemon::project::queued_jobs::legacy_job_wire_and_store_keep_default_semantics",
    );
    let store = JobStore::open(Arc::new(SqliteSessionStore::open(&s.work()).unwrap())).unwrap();
    let wire = serde_json::to_value(spec()).unwrap();
    let envelope: ProjectJobSpec = serde_json::from_value(wire).unwrap();
    envelope.validate().unwrap();
    assert!(envelope.project.is_none());
    let origin = JobOrigin::Push {
        session_id: "legacy".into(),
        command_id: "job".into(),
    };
    store.insert("job", &origin, &envelope.spec, "now").unwrap();
    assert_eq!(store.get("job").unwrap().unwrap().1, envelope.spec);
}
#[test]
fn named_job_requires_target_token_and_cannot_be_read_as_a_legacy_spec() {
    let s=crate::support::sandbox("daemon::project::queued_jobs::named_job_requires_target_token_and_cannot_be_read_as_a_legacy_spec");
    let store = JobStore::open(Arc::new(SqliteSessionStore::open(&s.work()).unwrap())).unwrap();
    let run = uuid::Uuid::new_v4();
    let mut envelope = ProjectJobSpec {
        spec: spec(),
        project: Some(ProjectLaunchRef {
            admission_token: Some(run.to_string()),
            project_id: ProjectId::new(),
            primary: RepoBindingId::new(),
            subdir: None,
            bindings: vec![],
            setup_source: SetupSource::Project,
        }),
        project_run: Some(run),
        context_identities: Default::default(),
    };
    let origin = JobOrigin::Push {
        session_id: "named".into(),
        command_id: "job".into(),
    };
    store
        .insert_project_job("job", &origin, &envelope, "now")
        .unwrap();
    assert_eq!(store.project_job("job").unwrap(), Some(envelope.clone()));
    assert!(store
        .get("job")
        .unwrap_err()
        .to_string()
        .contains("project_job_admission_required"));
    assert!(
        store
            .insert_project_job("job", &origin, &envelope, "later")
            .is_err(),
        "sealed jobs cannot be replaced"
    );
    envelope.project.as_mut().unwrap().admission_token = None;
    assert!(envelope.validate().is_err());
}
#[test]
fn project_requirement_in_a_pulled_lease_is_never_ignored() {
    let mut wire = serde_json::to_value(awman_wsp::conformance::work_item("one")).unwrap();
    wire["project"] = serde_json::json!({"id":uuid::Uuid::new_v4()});
    let error = serde_json::from_value::<awman_wsp::WorkItem>(wire).unwrap_err();
    assert!(
        error.to_string().contains("project_lease_unsupported"),
        "{error}"
    );
    assert!(!awman_wsp::features::ALL.contains(&awman_wsp::features::LEASE_PROJECTS));
}
