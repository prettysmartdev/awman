//! Project editor baseline, whole-candidate preview and batch save (WI 0118).
//!
//! Sandboxes are named `command::project::editor::<test name>`.
//!
//! Drives `ProjectEditor` — the operation the TUI, browser, CLI and HTTP
//! routes share — over private homes and repositories.
use super::journeys::World;
use awman::command::project::editor::{candidate_from_baseline, ProjectEditor};
use awman::command::project::ops::ProjectOperations;
use awman::command::project::session::BindingAuthorizer;
use awman::data::frontend_protocol::{RepoDraftSourceWire, RepoDraftWire};
use awman::data::project::approval::ProjectApprovalStore;
use awman::data::project::ProjectErrorCode;
use awman::data::project::*;
use awman::engine::git::GitEngine;

pub(super) struct Owner {
    pub store: ProjectStore,
    pub git: GitEngine,
}
impl Owner {
    pub fn new(w: &World) -> Self {
        Self {
            store: w.store(),
            git: w.git(),
        }
    }
    pub fn ops<'a>(&'a self, w: &'a World) -> ProjectOperations<'a> {
        ProjectOperations::new(
            &self.store,
            &self.git,
            &w.env,
            BindingAuthorizer::LocalOwner,
        )
    }
}

fn bytes(record: &ProjectRecord) -> String {
    std::fs::read_to_string(&record.config_path).unwrap()
}

fn approval(w: &World, id: ProjectId) -> Option<String> {
    ProjectApprovalStore::from_env(&w.env)
        .unwrap()
        .approved_digest(id)
        .unwrap()
}

fn fields(issues: &[ProjectEditorIssue]) -> Vec<(ProjectErrorCode, ProjectEditorField)> {
    issues.iter().map(|i| (i.code, i.field.clone())).collect()
}

#[test]
fn a_draft_spanning_several_sections_is_previewed_then_saved_in_one_write() {
    let w = World::new(
        "command::project::editor::a_draft_spanning_several_sections_is_previewed_then_saved_in_one_write",
    );
    let record = w.create("Shop", SetupSource::PrimaryRepo);
    let owner = Owner::new(&w);
    let ops = owner.ops(&w);
    let editor = ProjectEditor::new(&ops);
    let baseline = editor.open(record.metadata.id).unwrap();
    assert!(!baseline.read_only);
    assert!(baseline.approval_review.is_none());
    assert!(baseline
        .actions
        .is_available(ProjectManagementAction::EditConfig));
    // Ordinary configuration a project file may hold, with effective value
    // and provenance: never `project.*` metadata or global-only keys.
    assert!(!baseline.config.is_empty());
    assert!(baseline
        .config
        .iter()
        .all(|c| !c.key.starts_with("project") && c.key != "runtime.kind"));
    assert!(baseline.config.iter().all(|c| !c.provenance.is_empty()));

    let web = record.metadata.binding_by_slug("web").unwrap().id;
    let mut draft = candidate_from_baseline(&baseline);
    draft.metadata.name = "Store".into();
    draft.metadata.primary = CandidatePrimary::Existing(web);
    draft.config.push(CandidateConfigChange::Set {
        key: "agents.default".into(),
        value: "codex".into(),
    });
    let preview = editor.preview(record.metadata.id, &draft).unwrap();
    assert!(preview.ok, "{:?}", preview.issues);
    assert_eq!(preview.metadata_changes.len(), 2);
    assert_eq!(preview.config_changes.len(), 1);
    assert_eq!(preview.affected_bindings.len(), 2);
    // Preview writes nothing.
    assert_eq!(bytes(&w.record(record.metadata.id)), bytes(&record));

    let ProjectBatchSave::Saved { revision, baseline } =
        editor.save(record.metadata.id, &draft).unwrap()
    else {
        panic!("saved");
    };
    let saved = w.record(record.metadata.id);
    assert_eq!(saved.revision.as_str(), revision);
    assert_eq!(
        saved.status,
        ProjectStatus::Ready,
        "the save records its approval"
    );
    assert_eq!(saved.metadata.name.as_str(), "Store");
    assert_eq!(saved.metadata.primary_repo_id, web);
    assert_eq!(
        saved.dir, record.dir,
        "a rename keeps the identity and folder"
    );
    assert_eq!(
        saved
            .settings
            .agents
            .as_ref()
            .and_then(|a| a.default.as_deref()),
        Some("codex")
    );
    let agent = baseline
        .config
        .iter()
        .find(|c| c.key == "agents.default")
        .unwrap();
    assert_eq!(agent.provenance, "project");
    assert_eq!(
        approval(&w, record.metadata.id),
        Some(saved.metadata.digest())
    );

    // Saving the same draft again is a stale revision: nothing changes.
    let ProjectBatchSave::Refused { issues, .. } = editor.save(record.metadata.id, &draft).unwrap()
    else {
        panic!("refused");
    };
    assert_eq!(
        fields(&issues),
        [(
            ProjectErrorCode::ProjectRevisionConflict,
            ProjectEditorField::Revision
        )]
    );
}

#[test]
fn a_stale_revision_keeps_the_file_and_approval_and_returns_a_fresh_baseline() {
    let w = World::new(
        "command::project::editor::a_stale_revision_keeps_the_file_and_approval_and_returns_a_fresh_baseline",
    );
    let record = w.create("Shop", SetupSource::PrimaryRepo);
    let owner = Owner::new(&w);
    let ops = owner.ops(&w);
    let editor = ProjectEditor::new(&ops);
    let opened = editor.open(record.metadata.id).unwrap();
    // Someone else saves first.
    let mut other = candidate_from_baseline(&opened);
    other.metadata.name = "Elsewhere".into();
    assert!(editor.save(record.metadata.id, &other).unwrap().is_saved());
    let current = w.record(record.metadata.id);
    let digest = approval(&w, record.metadata.id);

    // This draft spans metadata and config; it is refused as a whole.
    let mut draft = candidate_from_baseline(&opened);
    draft.metadata.name = "Mine".into();
    draft.config.push(CandidateConfigChange::Set {
        key: "agents.default".into(),
        value: "codex".into(),
    });
    let kept = draft.clone();
    let ProjectBatchSave::Refused { issues, baseline } =
        editor.save(record.metadata.id, &draft).unwrap()
    else {
        panic!("refused");
    };
    assert_eq!(
        draft, kept,
        "the draft is the caller's and is never rewritten"
    );
    assert!(issues
        .iter()
        .any(|i| i.field == ProjectEditorField::Revision));
    let baseline = baseline.expect("a fresh baseline to retry against");
    assert_eq!(baseline.revision, current.revision.as_str());
    assert_eq!(baseline.name, "Elsewhere");
    assert_eq!(bytes(&w.record(record.metadata.id)), bytes(&current));
    assert_eq!(approval(&w, record.metadata.id), digest);

    // Retrying against the refreshed baseline succeeds.
    draft.opening_revision = baseline.revision.clone();
    assert!(editor.save(record.metadata.id, &draft).unwrap().is_saved());
}

#[test]
fn validation_failures_are_reported_per_field_and_write_nothing() {
    let w = World::new(
        "command::project::editor::validation_failures_are_reported_per_field_and_write_nothing",
    );
    let record = w.create("Shop", SetupSource::PrimaryRepo);
    let owner = Owner::new(&w);
    let ops = owner.ops(&w);
    let editor = ProjectEditor::new(&ops);
    let mut draft = candidate_from_baseline(&editor.open(record.metadata.id).unwrap());
    draft.metadata.name = String::new();
    draft.metadata.repos.push(CandidateRepo::New {
        repo: RepoDraftWire {
            slug: None,
            source: RepoDraftSourceWire::Local {
                path: w.s.work().join("missing"),
            },
            mount_scope: None,
        },
    });
    draft.config.push(CandidateConfigChange::Set {
        key: "project.name".into(),
        value: "Sneaky".into(),
    });
    draft.config.push(CandidateConfigChange::Set {
        key: "no.such.key".into(),
        value: "1".into(),
    });
    let preview = editor.preview(record.metadata.id, &draft).unwrap();
    assert!(!preview.ok);
    let found = fields(&preview.issues);
    assert!(
        found.contains(&(
            ProjectErrorCode::ProjectNameInvalid,
            ProjectEditorField::Name
        )),
        "{found:?}"
    );
    assert!(
        found.contains(&(
            ProjectErrorCode::ProjectBindingUnavailable,
            ProjectEditorField::Repo(2)
        )),
        "{found:?}"
    );
    assert!(found.contains(&(
        ProjectErrorCode::ProjectConfigMetadata,
        ProjectEditorField::Config("project.name".into())
    )));
    assert!(found.contains(&(
        ProjectErrorCode::ProjectConfigKeyInvalid,
        ProjectEditorField::Config("no.such.key".into())
    )));
    let ProjectBatchSave::Refused { .. } = editor.save(record.metadata.id, &draft).unwrap() else {
        panic!("refused");
    };
    assert_eq!(bytes(&w.record(record.metadata.id)), bytes(&record));

    // A binding listed twice, and a primary that is not in the result.
    let mut draft = candidate_from_baseline(&editor.open(record.metadata.id).unwrap());
    let first = draft.metadata.repos[0].clone();
    draft.metadata.repos = vec![first.clone(), first];
    draft.metadata.primary = CandidatePrimary::Index(7);
    let found = fields(&editor.preview(record.metadata.id, &draft).unwrap().issues);
    assert!(found.contains(&(
        ProjectErrorCode::ProjectBindingDuplicate,
        ProjectEditorField::Repo(1)
    )));
    assert!(found.contains(&(
        ProjectErrorCode::ProjectPrimaryRequired,
        ProjectEditorField::Primary
    )));
}

#[test]
fn a_live_writable_setup_lease_refuses_the_save_without_changing_approval() {
    let w = World::new(
        "command::project::editor::a_live_writable_setup_lease_refuses_the_save_without_changing_approval",
    );
    let record = w.create("Shop", SetupSource::Project);
    let owner = Owner::new(&w);
    let ops = owner.ops(&w);
    let editor = ProjectEditor::new(&ops);
    let mut draft = candidate_from_baseline(&editor.open(record.metadata.id).unwrap());
    draft.metadata.name = "Store".into();
    let digest = approval(&w, record.metadata.id);
    let lease = owner
        .store
        .leases()
        .acquire_writable_setup(record.metadata.id)
        .unwrap();
    let opened = editor.open(record.metadata.id).unwrap();
    assert!(opened
        .actions
        .is_available(ProjectManagementAction::EditMetadata));
    assert!(opened
        .actions
        .is_available(ProjectManagementAction::EditConfig));
    assert!(!opened.read_only);
    let ProjectBatchSave::Refused { issues, .. } = editor.save(record.metadata.id, &draft).unwrap()
    else {
        panic!("refused");
    };
    assert_eq!(issues[0].field, ProjectEditorField::Lease);
    assert_eq!(bytes(&w.record(record.metadata.id)), bytes(&record));
    assert_eq!(approval(&w, record.metadata.id), digest);
    drop(lease);
    assert!(editor.save(record.metadata.id, &draft).unwrap().is_saved());
}

#[test]
fn an_unapproved_project_opens_read_only_with_its_review_and_cannot_be_saved() {
    let w = World::new(
        "command::project::editor::an_unapproved_project_opens_read_only_with_its_review_and_cannot_be_saved",
    );
    let record = w.create("Shop", SetupSource::PrimaryRepo);
    super::management::edit_out_of_band(&record, |p| {
        p["name"] = "Renamed by an agent".into();
    });
    let owner = Owner::new(&w);
    let ops = owner.ops(&w);
    let editor = ProjectEditor::new(&ops);
    let baseline = editor.open(record.metadata.id).unwrap();
    assert!(baseline.read_only);
    assert!(baseline.config.is_empty());
    let review = baseline
        .approval_review
        .clone()
        .expect("the repair entry shows the review");
    assert_eq!(review.changes.len(), 1);
    assert!(baseline
        .actions
        .is_available(ProjectManagementAction::Approve));
    assert!(!baseline
        .actions
        .is_available(ProjectManagementAction::EditMetadata));
    // A typed edit of the renamed name never approves the agent's edit.
    let mut draft = candidate_from_baseline(&baseline);
    draft.metadata.name = "Shop".into();
    let ProjectBatchSave::Refused { issues, .. } = editor.save(record.metadata.id, &draft).unwrap()
    else {
        panic!("refused");
    };
    assert!(issues
        .iter()
        .any(|i| i.code == ProjectErrorCode::ProjectNeedsApproval));
    assert_eq!(
        w.record(record.metadata.id).status,
        ProjectStatus::NeedsApproval
    );
}

#[test]
fn stale_setup_save_reports_runtime_recovery_instead_of_an_active_chat() {
    let w = World::new("command::project::editor::stale_setup_save_reports_runtime_recovery_instead_of_an_active_chat");
    let record = w.create("Shop", SetupSource::Project);
    let owner = Owner::new(&w);
    let reconciler = super::lease_reconcile::reconciler(&w);
    let ops = owner.ops(&w).with_reconciler(&reconciler);
    let editor = ProjectEditor::new(&ops);
    let mut draft = candidate_from_baseline(&editor.open(record.metadata.id).unwrap());
    draft.metadata.name = "Store".into();
    let (_, marker) = super::lease_reconcile::crashed_use(
        &w,
        record.metadata.id,
        ProjectUseOwner::WritableSetup(uuid::Uuid::new_v4()),
    );
    w.docker.on(&["ps"]).exit(1);
    let before = bytes(&record);
    let ProjectBatchSave::Refused { issues, .. } = editor.save(record.metadata.id, &draft).unwrap()
    else {
        panic!("runtime inspection failure must block the save");
    };
    assert_eq!(issues[0].code, ProjectErrorCode::ProjectInUse);
    assert!(issues[0].message.contains("could not verify"), "{issues:?}");
    assert!(!issues[0].message.contains("close its active chat"));
    assert_eq!(before, bytes(&record));
    assert!(marker.exists());
    w.docker.on(&["ps"]).stdout("leftover-container\n").exit(0);
    let preview = editor.preview(record.metadata.id, &draft).unwrap();
    assert!(!preview.ok);
    assert!(preview.issues[0].message.contains("Stop and remove"));
    w.docker.on(&["ps"]).stdout("").exit(0);
    assert!(editor.save(record.metadata.id, &draft).unwrap().is_saved());
    assert!(!marker.exists());
}

#[test]
fn idle_tab_does_not_block_recovery_and_saving_project_settings() {
    let w = World::new(
        "command::project::editor::idle_tab_does_not_block_recovery_and_saving_project_settings",
    );
    let record = w.create("Shop", SetupSource::Project);
    let owner = Owner::new(&w);
    let _idle_tab = owner
        .store
        .leases()
        .acquire_use_for(
            record.metadata.id,
            ProjectUseOwner::Session(awman::data::session::SessionId::new()),
        )
        .unwrap();
    let (_, marker) = super::lease_reconcile::crashed_use(
        &w,
        record.metadata.id,
        ProjectUseOwner::WritableSetup(uuid::Uuid::new_v4()),
    );
    // An unrelated Default-project container is present. Only the named
    // project's label is relevant to recovery, even if it uses the same repo.
    w.docker.on(&["ps"]).stdout("default-project-container\n");
    let filter = format!("label=awman.project={}", record.metadata.id);
    w.docker
        .on(&["ps", "-a", "--no-trunc", "--filter", &filter])
        .stdout("");
    let reconciler = super::lease_reconcile::reconciler(&w);
    let ops = owner.ops(&w).with_reconciler(&reconciler);
    let editor = ProjectEditor::new(&ops);
    let baseline = editor.open(record.metadata.id).unwrap();
    assert!(!marker.exists());
    assert!(w
        .docker
        .calls()
        .iter()
        .any(|call| call.argv.contains(&filter)));
    assert!(baseline
        .actions
        .is_available(ProjectManagementAction::EditConfig));
    let mut draft = candidate_from_baseline(&baseline);
    draft.config.push(CandidateConfigChange::Set {
        key: "agents.default".into(),
        value: serde_json::json!("codex"),
    });
    assert!(editor.preview(record.metadata.id, &draft).unwrap().ok);
    assert!(editor.save(record.metadata.id, &draft).unwrap().is_saved());
}
