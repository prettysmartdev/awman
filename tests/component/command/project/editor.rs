//! Project editor baseline, whole-candidate preview and batch save (WI 0118).
//!
//! Sandboxes are named `command::project::editor::<test name>`.
//!
//! Drives `ProjectEditor` — the operation the TUI, CLI and HTTP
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

#[test]
fn typed_collections_round_trip_in_both_setup_modes_without_touching_other_files() {
    use awman::data::config::config_json::config_field_json;
    use awman::data::config::show::{ConfigDisposition, ConfigRowKind};
    use serde_json::json;
    let w = World::new("command::project::editor::typed_collections_round_trip_in_both_setup_modes_without_touching_other_files");
    let owner = Owner::new(&w);
    let ops = owner.ops(&w);
    let editor = ProjectEditor::new(&ops);
    let global_path = awman::data::config::file::global_config_path(&w.env).unwrap();
    let global_before = std::fs::read(&global_path).unwrap();
    for (name, mode) in [
        ("Primary", SetupSource::PrimaryRepo),
        ("Owned", SetupSource::Project),
    ] {
        let record = w.create(name, mode);
        let baseline = editor.open(record.metadata.id).unwrap();
        assert!(baseline.settings_error.is_none());
        for key in ["agents.flags", "workflows.dynamic.agentsToModels"] {
            let row = baseline.config.iter().find(|r| r.key == key).unwrap();
            assert!(matches!(row.shape, ConfigRowKind::MapHeader { .. }));
            assert!(row.meta.capabilities.add_member);
            assert!(!row.settable);
        }
        let skill = baseline
            .config
            .iter()
            .find(|r| r.key == "skills.setupDir")
            .unwrap();
        assert_eq!(skill.settable, mode == SetupSource::PrimaryRepo);
        if mode == SetupSource::Project {
            assert_eq!(skill.meta.disposition, ConfigDisposition::IgnoredForSetup);
        }
        let backend = baseline
            .config
            .iter()
            .find(|r| r.key == "tui.backend")
            .unwrap();
        assert!(!backend.settable);
        for key in [
            "runtime.builtin.imageSource",
            "runtime.builtin.images",
            "runtime.builtin.registries",
            "tui.integrations",
        ] {
            let row = baseline.config.iter().find(|r| r.key == key).unwrap();
            assert!(!row.meta.capabilities.any());
            assert_eq!(
                row.meta.file_target.as_ref().unwrap().path,
                record.config_path.display().to_string()
            );
        }
        let values = [
            (
                "agents.flags.42",
                json!(["--arg=a,b", "two words", "\"quoted\"", "\\path"]),
            ),
            (
                "workflows.dynamic.agentsToModels.custom-agent",
                json!(["model-a", "model-b"]),
            ),
            (
                "workflows.dynamic.guidance",
                json!([
                    "Plan first, then implement",
                    "null",
                    "Unicode λ, \"quotes\"\\\nsecond line"
                ]),
            ),
            ("overlays", json!(["env(A,B)", "a\\b,\"c\""])),
        ];
        let mut draft = candidate_from_baseline(&baseline);
        draft.config = values
            .iter()
            .map(|(key, value)| CandidateConfigChange::Set {
                key: (*key).into(),
                value: value.clone(),
            })
            .collect();
        let before = bytes(&record);
        let digest = approval(&w, record.metadata.id);
        let approvals_path = awman::data::fs::data_paths::data_home(&w.env)
            .unwrap()
            .join("project-approvals.json");
        let approval_bytes = std::fs::read(&approvals_path).unwrap();
        let preview = editor.preview(record.metadata.id, &draft).unwrap();
        assert!(preview.ok, "{:?}", preview.issues);
        assert!(preview.settings.unwrap().context.matches(&draft.metadata));
        assert_eq!(bytes(&w.record(record.metadata.id)), before);
        assert_eq!(approval(&w, record.metadata.id), digest);
        let ProjectBatchSave::Saved { baseline, .. } =
            editor.save(record.metadata.id, &draft).unwrap()
        else {
            panic!("save typed collections");
        };
        let saved = w.record(record.metadata.id).settings.to_value();
        for (key, value) in values {
            assert_eq!(config_field_json(&saved, key), Some(&value));
            let row = baseline.config.iter().find(|r| r.key == key).unwrap();
            assert_eq!(row.project_value, Some(value));
        }
        assert_eq!(approval(&w, record.metadata.id), digest);
        assert_eq!(std::fs::read(&approvals_path).unwrap(), approval_bytes);
        assert_eq!(std::fs::read(&global_path).unwrap(), global_before);
        assert!(!w.api.join(".awman/config.json").exists());
        assert!(!w.web.join(".awman/config.json").exists());
        // A row is a project-local position, with no misleading effective index.
        let entries: Vec<_> = baseline
            .config
            .iter()
            .filter(|r| {
                r.meta.collection.as_deref() == Some("workflows.dynamic.guidance")
                    && r.meta.list_index.is_some()
            })
            .collect();
        assert_eq!(entries.len(), 3);
        assert_eq!(entries[1].project_value, Some(json!("null")));
        assert!(entries.iter().all(|r| r.effective_value.is_none()));
    }
    assert!(w.docker.calls().is_empty(), "editing must not probe Docker");
}

#[test]
fn preview_refreshes_candidate_context_and_confines_the_effective_dockerfile() {
    use serde_json::json;
    let w = World::new("command::project::editor::preview_refreshes_candidate_context_and_confines_the_effective_dockerfile");
    let record = w.create("Shop", SetupSource::PrimaryRepo);
    let owner = Owner::new(&w);
    let ops = owner.ops(&w);
    let editor = ProjectEditor::new(&ops);
    let baseline = editor.open(record.metadata.id).unwrap();
    let mut draft = candidate_from_baseline(&baseline);
    draft.config.push(CandidateConfigChange::Set {
        key: "runtime.dockerfile".into(),
        value: json!("future/Dockerfile"),
    });
    let before = bytes(&record);
    let digest = approval(&w, record.metadata.id);
    let preview = editor.preview(record.metadata.id, &draft).unwrap();
    assert!(!preview.ok);
    let error = preview
        .issues
        .iter()
        .find(|i| i.field == ProjectEditorField::Config("runtime.dockerfile".into()))
        .unwrap();
    assert!(error.message.contains("project layer"), "{error:?}");
    assert!(
        error.message.contains(&w.api.display().to_string()),
        "{error:?}"
    );
    assert!(matches!(
        editor.save(record.metadata.id, &draft).unwrap(),
        ProjectBatchSave::Refused { .. }
    ));
    assert_eq!(bytes(&w.record(record.metadata.id)), before);
    assert_eq!(approval(&w, record.metadata.id), digest);
    // An absent future file is valid; only its path must be confined.
    draft.config[0] = CandidateConfigChange::Set {
        key: "runtime.dockerfile".into(),
        value: json!(w.api.join("future/Dockerfile")),
    };
    assert!(editor.preview(record.metadata.id, &draft).unwrap().ok);
    draft.metadata.primary =
        CandidatePrimary::Existing(record.metadata.binding_by_slug("web").unwrap().id);
    let preview = editor.preview(record.metadata.id, &draft).unwrap();
    assert!(!preview.ok, "the former primary's absolute path must fail");
    let settings = preview.settings.unwrap();
    assert!(settings.context.matches(&draft.metadata));
    let docker = settings
        .entries
        .iter()
        .find(|r| r.key == "runtime.dockerfile")
        .unwrap();
    assert!(docker
        .meta
        .help
        .as_ref()
        .unwrap()
        .contains(&w.web.display().to_string()));
    draft.metadata.setup_source = SetupSource::Project;
    draft.config[0] = CandidateConfigChange::Set {
        key: "runtime.dockerfile".into(),
        value: json!("future/Dockerfile"),
    };
    let preview = editor.preview(record.metadata.id, &draft).unwrap();
    assert!(preview.ok, "{:?}", preview.issues);
    let settings = preview.settings.unwrap();
    assert!(settings.context.matches(&draft.metadata));
    assert!(
        !settings
            .entries
            .iter()
            .find(|r| r.key == "skills.setupDir")
            .unwrap()
            .settable
    );
    assert!(editor.save(record.metadata.id, &draft).unwrap().is_saved());
}

#[test]
fn malformed_collections_and_cross_layer_names_refuse_the_entire_candidate() {
    use serde_json::json;
    let w = World::new("command::project::editor::malformed_collections_and_cross_layer_names_refuse_the_entire_candidate");
    let global = awman::data::config::file::global_config_path(&w.env).unwrap();
    let mut doc: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&global).unwrap()).unwrap();
    doc["agents"]["flags"] = json!({"my-agent": ["global"]});
    doc["workflows"] =
        json!({"dynamic":{"guidance":(0..49).map(|i| format!("global {i}")).collect::<Vec<_>>()}});
    std::fs::write(&global, doc.to_string()).unwrap();
    let record = w.create("Shop", SetupSource::Project);
    let owner = Owner::new(&w);
    let ops = owner.ops(&w);
    let editor = ProjectEditor::new(&ops);
    let baseline = editor.open(record.metadata.id).unwrap();
    let before = bytes(&record);
    let digest = approval(&w, record.metadata.id);
    for (key, value) in [
        (
            "workflows.dynamic.guidance",
            json!("Plan first, then implement"),
        ),
        ("workflows.dynamic.guidance", json!([" "])),
        ("workflows.dynamic.guidance", json!(["x".repeat(1001)])),
        ("workflows.dynamic.guidance", json!(["one", "two"])),
        (
            "workflows.dynamic.guidance.0",
            json!("numeric paths are not schema leaves"),
        ),
        ("agents.flags.my_agent", json!(["--new"])),
        ("agents.flags.Bad", json!(["--new"])),
        ("agents.flags.custom", json!([1])),
        ("runtime.kind", json!("docker")),
    ] {
        let mut draft = candidate_from_baseline(&baseline);
        draft.metadata.name = "Must not persist".into();
        draft.config.push(CandidateConfigChange::Set {
            key: key.into(),
            value,
        });
        let preview = editor.preview(record.metadata.id, &draft).unwrap();
        assert!(!preview.ok, "accepted invalid {key}");
        assert!(matches!(
            editor.save(record.metadata.id, &draft).unwrap(),
            ProjectBatchSave::Refused { .. }
        ));
        assert_eq!(bytes(&w.record(record.metadata.id)), before);
        assert_eq!(approval(&w, record.metadata.id), digest);
    }
}

#[test]
fn setup_resolution_errors_are_visible_and_do_not_hide_the_metadata_draft() {
    let w = World::new("command::project::editor::setup_resolution_errors_are_visible_and_do_not_hide_the_metadata_draft");
    let record = w.create("Shop", SetupSource::PrimaryRepo);
    std::fs::create_dir_all(w.api.join(".awman")).unwrap();
    std::fs::write(w.api.join(".awman/config.json"), "{broken json").unwrap();
    let owner = Owner::new(&w);
    let ops = owner.ops(&w);
    let editor = ProjectEditor::new(&ops);
    let baseline = editor.open(record.metadata.id).unwrap();
    assert_eq!(baseline.name, "Shop");
    assert_eq!(baseline.repos.len(), 2);
    assert!(baseline.settings_context.is_some());
    let error = baseline
        .settings_error
        .as_ref()
        .expect("resolution error is surfaced");
    assert!(!error.message.is_empty());
    assert!(error.recovery.contains("Repair"));
    let mut draft = candidate_from_baseline(&baseline);
    draft.metadata.name = "Correction retained".into();
    let preview = editor.preview(record.metadata.id, &draft).unwrap();
    assert!(!preview.ok);
    assert!(preview.settings.unwrap().error.is_some());
    assert_eq!(draft.metadata.name, "Correction retained");
    assert_eq!(bytes(&w.record(record.metadata.id)), bytes(&record));
}

#[test]
fn stored_restricted_and_ignored_values_stay_visible_and_explicitly_removable() {
    use awman::data::config::config_json::{config_field_json, set_config_field};
    use serde_json::json;
    let w = World::new("command::project::editor::stored_restricted_and_ignored_values_stay_visible_and_explicitly_removable");
    let owner = Owner::new(&w);
    let record = w.create("Shop", SetupSource::Project);
    owner
        .store
        .update_settings(record.metadata.id, &record.revision, &mut |doc| {
            for (key, value) in [
                ("tui.backend", json!("builtin")),
                ("tui.integrations.fake.enabled", json!("off")),
                ("skills.setupDir", json!("skills")),
            ] {
                set_config_field(doc, key, value);
            }
            Ok(())
        })
        .unwrap();
    let ops = owner.ops(&w);
    let editor = ProjectEditor::new(&ops);
    let baseline = editor.open(record.metadata.id).unwrap();
    let mut draft = candidate_from_baseline(&baseline);
    for key in [
        "tui.backend",
        "tui.integrations.fake.enabled",
        "skills.setupDir",
    ] {
        let row = baseline.config.iter().find(|r| r.key == key).unwrap();
        assert!(row.project_value.is_some());
        assert!(!row.settable);
        assert!(!row.meta.capabilities.add_member);
        assert!(row.meta.capabilities.remove_override);
        assert!(row.meta.reason.is_some());
        draft
            .config
            .push(CandidateConfigChange::Unset { key: key.into() });
    }
    let object = baseline
        .config
        .iter()
        .find(|r| r.key == "tui.integrations.fake")
        .unwrap();
    assert!(!object.meta.capabilities.any());
    assert!(object.meta.file_target.is_some());
    assert!(editor.save(record.metadata.id, &draft).unwrap().is_saved());
    let doc = w.record(record.metadata.id).settings.to_value();
    assert!(config_field_json(&doc, "skills.setupDir").is_none());
    assert!(config_field_json(&doc, "tui.backend").is_none());
    assert!(config_field_json(&doc, "tui.integrations.fake.enabled").is_none());
}

#[test]
fn work_item_exception_and_ordinary_shadowing_follow_candidate_primary_in_both_modes() {
    use serde_json::json;
    let w = World::new("command::project::editor::work_item_exception_and_ordinary_shadowing_follow_candidate_primary_in_both_modes");
    for (root, dir, agent) in [
        (&w.api, "api-items", "claude"),
        (&w.web, "web-items", "gemini"),
    ] {
        std::fs::create_dir_all(root.join(".awman")).unwrap();
        std::fs::write(
            root.join(".awman/config.json"),
            json!({"workItems":{"dir":dir}, "agents":{"default":agent}}).to_string(),
        )
        .unwrap();
    }
    let owner = Owner::new(&w);
    let ops = owner.ops(&w);
    let editor = ProjectEditor::new(&ops);
    for (name, mode) in [
        ("Primary", SetupSource::PrimaryRepo),
        ("Owned", SetupSource::Project),
    ] {
        let record = w.create(name, mode);
        let mut draft = candidate_from_baseline(&editor.open(record.metadata.id).unwrap());
        draft.config = vec![
            CandidateConfigChange::Set {
                key: "workItems.dir".into(),
                value: json!("project-items"),
            },
            CandidateConfigChange::Set {
                key: "agents.default".into(),
                value: json!("codex"),
            },
        ];
        let ProjectBatchSave::Saved { baseline, .. } =
            editor.save(record.metadata.id, &draft).unwrap()
        else {
            panic!("save");
        };
        let items = baseline
            .config
            .iter()
            .find(|r| r.key == "workItems.dir")
            .unwrap();
        assert_eq!(items.effective_value, Some(json!("project-items")));
        assert_eq!(items.provenance, "project");
        assert!(items
            .meta
            .help
            .as_ref()
            .unwrap()
            .contains("both setup modes"));
        let agent = baseline
            .config
            .iter()
            .find(|r| r.key == "agents.default")
            .unwrap();
        assert_eq!(agent.project_value, Some(json!("codex")));
        if mode == SetupSource::PrimaryRepo {
            assert_eq!(agent.effective_value, Some(json!("claude")));
            assert!(agent
                .meta
                .help
                .as_ref()
                .unwrap()
                .contains("shadowed by the repo"));
        } else {
            assert_eq!(agent.effective_value, Some(json!("codex")));
        }
        let mut draft = candidate_from_baseline(&baseline);
        draft.metadata.primary = CandidatePrimary::Index(1);
        let preview = editor.preview(record.metadata.id, &draft).unwrap();
        assert!(preview.ok, "{:?}", preview.issues);
        let settings = preview.settings.unwrap();
        assert!(settings.context.matches(&draft.metadata));
        let items = settings
            .entries
            .iter()
            .find(|r| r.key == "workItems.dir")
            .unwrap();
        assert!(items
            .meta
            .help
            .as_ref()
            .unwrap()
            .contains(&w.web.display().to_string()));
        assert_eq!(items.effective_value, Some(json!("project-items")));
    }
}

#[test]
fn collection_candidates_respect_observer_and_non_owner_authority() {
    use awman::command::session_create::SessionCreatePolicy;
    use serde_json::json;
    let w = World::new(
        "command::project::editor::collection_candidates_respect_observer_and_non_owner_authority",
    );
    let record = w.create("Shop", SetupSource::Project);
    let owner = Owner::new(&w);
    let policy = SessionCreatePolicy::new(
        vec![w.api.clone(), w.web.clone()],
        w.s.work().join("clones"),
    );
    let observer = owner.ops(&w).as_observer(true);
    let api = ProjectOperations::new(
        &owner.store,
        &owner.git,
        &w.env,
        BindingAuthorizer::ApiPolicy {
            policy: &policy,
            git: &owner.git,
        },
    );
    let before = bytes(&record);
    let digest = approval(&w, record.metadata.id);
    for (ops, code) in [
        (&observer, ProjectErrorCode::ProjectObserverForbidden),
        (&api, ProjectErrorCode::ProjectOwnerOnly),
    ] {
        let editor = ProjectEditor::new(ops);
        let baseline = editor.open(record.metadata.id).unwrap();
        assert!(baseline.config.iter().all(|r| !r.meta.capabilities.any()));
        assert!(baseline.settings_context.is_none() || ops.is_observer());
        let mut draft = candidate_from_baseline(&baseline);
        draft.metadata.name = "Unauthorized metadata too".into();
        draft.config.push(CandidateConfigChange::Set {
            key: "agents.flags.42".into(),
            value: json!(["--flag=a,b"]),
        });
        draft.config.push(CandidateConfigChange::Set {
            key: "workflows.dynamic.guidance".into(),
            value: json!(["one, instruction"]),
        });
        assert_eq!(
            editor.preview(record.metadata.id, &draft).unwrap().issues[0].code,
            code
        );
        let ProjectBatchSave::Refused { issues, .. } =
            editor.save(record.metadata.id, &draft).unwrap()
        else {
            panic!("refused");
        };
        assert_eq!(issues[0].code, code);
        assert_eq!(bytes(&w.record(record.metadata.id)), before);
        assert_eq!(approval(&w, record.metadata.id), digest);
    }
    let owner_ops = owner.ops(&w);
    let owner_editor = ProjectEditor::new(&owner_ops);
    let mut valid = candidate_from_baseline(&owner_editor.open(record.metadata.id).unwrap());
    valid.config.push(CandidateConfigChange::Set {
        key: "runtime.dockerfile".into(),
        value: json!("future/Dockerfile"),
    });
    assert!(owner_editor
        .save(record.metadata.id, &valid)
        .unwrap()
        .is_saved());
    let api_editor = ProjectEditor::new(&api);
    let mut metadata_only = candidate_from_baseline(&api_editor.open(record.metadata.id).unwrap());
    metadata_only.metadata.setup_source = SetupSource::PrimaryRepo;
    let preview = api_editor
        .preview(record.metadata.id, &metadata_only)
        .unwrap();
    assert!(!preview.ok);
    assert!(preview.settings.is_none());
    let message = serde_json::to_string(&preview.issues).unwrap();
    assert!(message.contains("runtime.dockerfile"));
    assert!(
        !message.contains(&record.dir.display().to_string()),
        "private project folder leaked: {message}"
    );
}

#[test]
fn project_catalogue_dispositions_cover_the_current_schema_including_empty_collections() {
    use awman::data::config::{
        fields::{self, KeyShape},
        show::ConfigDisposition,
    };
    let w = World::new("command::project::editor::project_catalogue_dispositions_cover_the_current_schema_including_empty_collections");
    let record = w.create("Shop", SetupSource::PrimaryRepo);
    let owner = Owner::new(&w);
    let empty = ProjectEditor::new(&owner.ops(&w))
        .open(record.metadata.id)
        .unwrap();
    let group = empty
        .config
        .iter()
        .find(|r| r.key == "agents.hostSettings.overrides")
        .expect("empty nested family has file guidance");
    assert_eq!(group.meta.disposition, ConfigDisposition::FileOnly);
    assert!(!group.meta.capabilities.any());
    assert_eq!(
        group.meta.file_target.as_ref().unwrap().path,
        record.config_path.display().to_string()
    );
    // Nested leaves have no synthetic members. Bind one name to exercise
    // each leaf in that family, while leaving the two editable maps absent.
    owner
        .store
        .update_settings(record.metadata.id, &record.revision, &mut |doc| {
            awman::data::config::config_json::set_config_field(
                doc,
                "agents.hostSettings.overrides.custom",
                serde_json::json!({"maxBytes":"128MiB", "maxEntries":5000, "exclude":["cache"]}),
            );
            Ok(())
        })
        .unwrap();
    let ops = owner.ops(&w);
    let baseline = ProjectEditor::new(&ops).open(record.metadata.id).unwrap();
    for key in fields::CONFIG_KEYS
        .iter()
        .filter(|k| fields::is_project_setting(k))
    {
        if let Some(path) = fields::nested_file_header(key) {
            let group = baseline.config.iter().find(|r| r.key == path).unwrap();
            assert_eq!(
                group.meta.disposition,
                ConfigDisposition::FileOnly,
                "{}",
                key.path
            );
            assert!(group.meta.reason.is_some());
        }
        let matching: Vec<_> = baseline
            .config
            .iter()
            .filter(|r| {
                fields::resolve(&r.key)
                    .ok()
                    .is_some_and(|resolved| resolved.key.path == key.path)
                    || fields::resolve_header(&r.key)
                        .is_some_and(|header| header.key.path == key.path)
            })
            .collect();
        // An absent integration has a discoverable process-scoped object group;
        // no fictitious enabled member should be synthesized.
        if key.path == "tui.integrations.*.enabled" {
            assert!(baseline.config.iter().any(|r| r.key == "tui.integrations"
                && r.meta.disposition == ConfigDisposition::Restricted));
            continue;
        }
        assert!(
            !matching.is_empty(),
            "missing disposition for {} ({:?})",
            key.path,
            fields::key_shape(key)
        );
        for row in matching {
            match fields::key_shape(key) {
                KeyShape::Object | KeyShape::ObjectMember => {
                    assert!(!row.meta.capabilities.any());
                    assert!(row.meta.file_target.is_some());
                }
                KeyShape::MapMember | KeyShape::List => {
                    assert_eq!(row.meta.disposition, ConfigDisposition::Collection);
                    if row.shape.is_header() {
                        assert!(
                            row.meta.capabilities.add_member,
                            "{} has no add route",
                            row.key
                        );
                    }
                }
                KeyShape::NestedLeaf
                    if row.shape == awman::data::config::show::ConfigRowKind::ObjectHeader =>
                {
                    assert_eq!(row.meta.disposition, ConfigDisposition::FileOnly);
                    assert!(!row.meta.capabilities.any());
                }
                _ if key.path == "tui.backend" => {
                    assert_eq!(row.meta.disposition, ConfigDisposition::Restricted)
                }
                _ => assert!(
                    row.settable,
                    "ordinary {} must retain its editor behavior",
                    key.path
                ),
            }
        }
    }
    for row in &baseline.config {
        let key = fields::resolve(&row.key)
            .ok()
            .map(|r| r.key)
            .or_else(|| fields::resolve_header(&row.key).map(|h| h.key))
            .or_else(|| {
                row.meta
                    .collection
                    .as_deref()
                    .and_then(|path| fields::resolve_header(path).map(|h| h.key))
            })
            .unwrap_or_else(|| panic!("row {} has no catalogue descriptor", row.key));
        assert!(
            fields::is_project_setting(key),
            "inadmissible row {}",
            row.key
        );
    }
    assert!(baseline
        .config
        .iter()
        .all(|r| !r.key.starts_with("project.")
            && !r.key.starts_with("workItems.providers.")
            && r.key != "runtime.kind"));
}

#[tokio::test]
async fn editing_project_process_settings_does_not_rerun_integration_detection() {
    use awman::command::engine_handoff::{decide, DaemonProbe, Decision, HandoffInputs};
    use awman::command::integrations::{
        switch_is_off, HostRequirement, Integration, IntegrationRegistry,
    };
    use awman::data::annotations::Annotations;
    use awman::data::config::{EffectiveConfig, EnvSnapshot};
    use std::sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    };
    struct FakeDescriptor(Arc<AtomicUsize>);
    impl Integration for FakeDescriptor {
        fn name(&self) -> &'static str {
            "fake"
        }
        fn detect(&self, _: &EnvSnapshot, config: &EffectiveConfig) -> HostRequirement {
            self.0.fetch_add(1, Ordering::SeqCst);
            if switch_is_off("fake", config) {
                HostRequirement::None
            } else {
                HostRequirement::Optional(
                    Annotations::try_from_pairs([("fake/host", "present")]).unwrap(),
                )
            }
        }
    }
    let w = World::new("command::project::editor::editing_project_process_settings_does_not_rerun_integration_detection");
    let session = w.default_session(&w.api);
    let process = session.effective_config().clone();
    let calls = Arc::new(AtomicUsize::new(0));
    assert!(IntegrationRegistry::compiled_in().names().is_empty());
    let registry = IntegrationRegistry::with(vec![Arc::new(FakeDescriptor(calls.clone()))]);
    let detected = registry.detect_all(&w.env, &process).unwrap();
    assert_eq!(detected.annotations.get("fake/host"), Some("present"));
    let selected = decide(&HandoffInputs {
        backend: process.tui_backend(),
        requirement: detected.requirement,
        engine_configured_on: false,
        daemon: DaemonProbe::NotRunning,
        this_build: "test".into(),
    });
    assert_eq!(selected, Decision::Builtin);
    let record = w.create("Shop", SetupSource::Project);
    let owner = Owner::new(&w);
    let ops = owner.ops(&w);
    let editor = ProjectEditor::new(&ops);
    let mut draft = candidate_from_baseline(&editor.open(record.metadata.id).unwrap());
    // File-admissible process settings remain valid hand-built writes; editor
    // restrictions describe the running process, not a new file permission.
    draft.config = vec![
        CandidateConfigChange::Set {
            key: "tui.backend".into(),
            value: serde_json::json!("daemon"),
        },
        CandidateConfigChange::Set {
            key: "tui.integrations.fake.enabled".into(),
            value: serde_json::json!("off"),
        },
    ];
    assert!(editor.preview(record.metadata.id, &draft).unwrap().ok);
    assert!(editor.save(record.metadata.id, &draft).unwrap().is_saved());
    use awman::command::instance::{
        backend::InstanceBackend, frontend::PlainPresentation, local::LocalInstanceBackend,
        InstanceParts,
    };
    use awman::data::frontend_protocol::{ProjectRequest, ProjectResponse, ProjectResult};
    let env = w.env.clone();
    let source = env.clone();
    let instance = LocalInstanceBackend::open(InstanceParts {
        catalogue: awman::command::dispatch::catalogue::CommandCatalogue::get(),
        engines: awman::command::dispatch::Engines::for_env(env.clone()).unwrap(),
        session_manager: Arc::new(awman::data::session_manager::SessionManager::in_memory(env)),
        runtime: tokio::runtime::Handle::current(),
        env: Arc::new(move || source.clone()),
        presentation: Arc::new(PlainPresentation),
    });
    assert!(matches!(
        instance.project_request(ProjectRequest::Select {
            project_id: Some(record.metadata.id)
        }),
        ProjectResult::Ok {
            response: ProjectResponse::Selected { .. }
        }
    ));
    let saved = editor.open(record.metadata.id).unwrap();
    assert!(saved
        .config
        .iter()
        .filter(|r| r.key.starts_with("tui.integrations") || r.key == "tui.backend")
        .all(|r| !r.meta.capabilities.set && !r.meta.capabilities.add_member));
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    assert!(!switch_is_off("fake", &process));
    assert_eq!(
        process.tui_backend(),
        awman::data::config::tui::TuiBackend::Auto
    );
}

#[test]
fn project_list_positions_remain_local_through_removal_and_empty_then_inherit() {
    use awman::data::config::{config_json::config_field_json, show::ConfigListEdit};
    use serde_json::json;
    let w = World::new("command::project::editor::project_list_positions_remain_local_through_removal_and_empty_then_inherit");
    let global = awman::data::config::file::global_config_path(&w.env).unwrap();
    let mut doc: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&global).unwrap()).unwrap();
    doc["workflows"] = json!({"dynamic":{"guidance":["same", "global only"]}});
    std::fs::write(&global, doc.to_string()).unwrap();
    let global_before = std::fs::read(&global).unwrap();
    let record = w.create("Shop", SetupSource::Project);
    let owner = Owner::new(&w);
    let ops = owner.ops(&w);
    let editor = ProjectEditor::new(&ops);
    let digest = approval(&w, record.metadata.id);
    let field = "workflows.dynamic.guidance";
    let mut draft = candidate_from_baseline(&editor.open(record.metadata.id).unwrap());
    let original = json!(["same", "same", "local, third"]);
    draft.config.push(CandidateConfigChange::Set {
        key: field.into(),
        value: original.clone(),
    });
    let ProjectBatchSave::Saved { baseline, .. } = editor.save(record.metadata.id, &draft).unwrap()
    else {
        panic!("save");
    };
    let parent = baseline.config.iter().find(|r| r.key == field).unwrap();
    assert_eq!(parent.project_value, Some(original.clone()));
    assert_eq!(
        parent.effective_value,
        Some(json!(["same", "global only", "local, third"]))
    );
    // Removing the middle local duplicate then editing the next item uses
    // the shortened local array, independent of effective deduplication.
    let removed = ConfigListEdit::remove(Some(&original), 1).unwrap();
    let replaced = ConfigListEdit::replace(Some(&removed.to_value()), 1, "replacement, λ").unwrap();
    draft = candidate_from_baseline(&baseline);
    draft.config = vec![CandidateConfigChange::set_list(field, &replaced)];
    assert!(editor.save(record.metadata.id, &draft).unwrap().is_saved());
    assert_eq!(
        config_field_json(&w.record(record.metadata.id).settings.to_value(), field),
        Some(&json!(["same", "replacement, λ"]))
    );
    let baseline = editor.open(record.metadata.id).unwrap();
    draft = candidate_from_baseline(&baseline);
    draft.config = vec![CandidateConfigChange::set_list(
        field,
        &ConfigListEdit::whole(vec![]),
    )];
    let ProjectBatchSave::Saved { baseline, .. } = editor.save(record.metadata.id, &draft).unwrap()
    else {
        panic!("save empty");
    };
    let parent = baseline.config.iter().find(|r| r.key == field).unwrap();
    assert_eq!(parent.project_value, Some(json!([])));
    assert_eq!(parent.effective_value, Some(json!(["same", "global only"])));
    assert!(parent.meta.capabilities.remove_override);
    draft = candidate_from_baseline(&baseline);
    draft.config = vec![CandidateConfigChange::Unset { key: field.into() }];
    let ProjectBatchSave::Saved { baseline, .. } = editor.save(record.metadata.id, &draft).unwrap()
    else {
        panic!("inherit");
    };
    let parent = baseline.config.iter().find(|r| r.key == field).unwrap();
    assert_eq!(parent.project_value, None);
    assert_eq!(parent.effective_value, Some(json!(["same", "global only"])));
    assert!(!parent.meta.capabilities.remove_override);
    assert_eq!(std::fs::read(&global).unwrap(), global_before);
    assert_eq!(approval(&w, record.metadata.id), digest);
}

#[test]
fn stale_collection_candidates_return_fresh_typed_rows_without_merging_old_positions() {
    use serde_json::json;
    let w = World::new("command::project::editor::stale_collection_candidates_return_fresh_typed_rows_without_merging_old_positions");
    let record = w.create("Shop", SetupSource::Project);
    let owner = Owner::new(&w);
    let ops = owner.ops(&w);
    let editor = ProjectEditor::new(&ops);
    let opened = editor.open(record.metadata.id).unwrap();
    let mut other = candidate_from_baseline(&opened);
    other.config = vec![CandidateConfigChange::Set {
        key: "workflows.dynamic.guidance".into(),
        value: json!(["new first", "new, second"]),
    }];
    assert!(editor.save(record.metadata.id, &other).unwrap().is_saved());
    let current = w.record(record.metadata.id);
    let before = bytes(&current);
    let digest = approval(&w, record.metadata.id);
    let mut stale = candidate_from_baseline(&opened);
    stale.config = vec![CandidateConfigChange::Set {
        key: "workflows.dynamic.guidance".into(),
        value: json!(["old position edit"]),
    }];
    let ProjectBatchSave::Refused { issues, baseline } =
        editor.save(record.metadata.id, &stale).unwrap()
    else {
        panic!("stale refusal");
    };
    assert!(issues
        .iter()
        .any(|i| i.code == ProjectErrorCode::ProjectRevisionConflict));
    let fresh = baseline.unwrap();
    assert_eq!(
        fresh
            .config
            .iter()
            .find(|r| r.key == "workflows.dynamic.guidance")
            .unwrap()
            .project_value,
        Some(json!(["new first", "new, second"]))
    );
    assert_eq!(
        stale.config[0],
        CandidateConfigChange::Set {
            key: "workflows.dynamic.guidance".into(),
            value: json!(["old position edit"])
        }
    );
    assert_eq!(bytes(&w.record(record.metadata.id)), before);
    assert_eq!(approval(&w, record.metadata.id), digest);
}

#[test]
fn inherited_map_members_and_final_removal_preserve_whole_map_replacement() {
    use awman::data::config::config_json::config_field_json;
    use serde_json::json;
    let w = World::new("command::project::editor::inherited_map_members_and_final_removal_preserve_whole_map_replacement");
    let global = awman::data::config::file::global_config_path(&w.env).unwrap();
    let mut doc: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&global).unwrap()).unwrap();
    doc["agents"]["flags"] = json!({"inherited":["--global,token"]});
    std::fs::write(&global, doc.to_string()).unwrap();
    let record = w.create("Shop", SetupSource::PrimaryRepo);
    let owner = Owner::new(&w);
    let ops = owner.ops(&w);
    let editor = ProjectEditor::new(&ops);
    let baseline = editor.open(record.metadata.id).unwrap();
    let inherited = baseline
        .config
        .iter()
        .find(|r| r.key == "agents.flags.inherited")
        .unwrap();
    assert!(inherited.settable && inherited.meta.capabilities.add_member);
    assert!(!inherited.meta.capabilities.remove_override);
    assert_eq!(inherited.project_value, None);
    assert_eq!(inherited.effective_value, Some(json!(["--global,token"])));
    let mut draft = candidate_from_baseline(&baseline);
    draft.config = vec![CandidateConfigChange::Set {
        key: "agents.flags.42".into(),
        value: json!(["--project,token"]),
    }];
    assert!(editor.save(record.metadata.id, &draft).unwrap().is_saved());
    std::fs::create_dir_all(w.api.join(".awman")).unwrap();
    std::fs::write(
        w.api.join(".awman/config.json"),
        json!({"agents":{"flags":{"repo-only":["--repo"]}}}).to_string(),
    )
    .unwrap();
    let baseline = editor.open(record.metadata.id).unwrap();
    let stored = baseline
        .config
        .iter()
        .find(|r| r.key == "agents.flags.42")
        .unwrap();
    assert_eq!(stored.project_value, Some(json!(["--project,token"])));
    assert_eq!(stored.effective_value, None);
    assert!(stored
        .meta
        .help
        .as_ref()
        .unwrap()
        .contains("shadowed by the repo"));
    let inherited = baseline
        .config
        .iter()
        .find(|r| r.key == "agents.flags.inherited")
        .unwrap();
    assert!(!inherited.meta.capabilities.remove_override);
    draft = candidate_from_baseline(&baseline);
    draft.config = vec![CandidateConfigChange::Unset {
        key: "agents.flags.42".into(),
    }];
    assert!(editor.save(record.metadata.id, &draft).unwrap().is_saved());
    assert_eq!(
        config_field_json(
            &w.record(record.metadata.id).settings.to_value(),
            "agents.flags"
        ),
        Some(&json!({}))
    );
    let baseline = editor.open(record.metadata.id).unwrap();
    assert!(baseline
        .config
        .iter()
        .any(|r| r.key == "agents.flags" && r.meta.capabilities.add_member));
    assert_eq!(
        baseline
            .config
            .iter()
            .find(|r| r.key == "agents.flags.repo-only")
            .unwrap()
            .effective_value,
        Some(json!(["--repo"]))
    );
}

#[cfg(unix)]
#[test]
fn a_dockerfile_symlink_inside_the_candidate_root_refuses_the_whole_save() {
    let w = World::new("command::project::editor::a_dockerfile_symlink_inside_the_candidate_root_refuses_the_whole_save");
    let record = w.create("Shop", SetupSource::Project);
    std::os::unix::fs::symlink(
        w.web.join("Dockerfile.dev"),
        record.dir.join("linked-Dockerfile"),
    )
    .unwrap();
    let owner = Owner::new(&w);
    let ops = owner.ops(&w);
    let editor = ProjectEditor::new(&ops);
    let mut draft = candidate_from_baseline(&editor.open(record.metadata.id).unwrap());
    draft.metadata.name = "Must stay Shop".into();
    draft.config.push(CandidateConfigChange::Set {
        key: "runtime.dockerfile".into(),
        value: serde_json::json!("linked-Dockerfile"),
    });
    let before = bytes(&record);
    let digest = approval(&w, record.metadata.id);
    let preview = editor.preview(record.metadata.id, &draft).unwrap();
    assert!(!preview.ok);
    let error = preview
        .issues
        .iter()
        .find(|i| i.field == ProjectEditorField::Config("runtime.dockerfile".into()))
        .unwrap();
    assert!(error.message.contains("project layer"), "{error:?}");
    assert!(
        error.message.contains(&record.dir.display().to_string()),
        "{error:?}"
    );
    assert!(error.message.contains("linked"), "{error:?}");
    assert!(matches!(
        editor.save(record.metadata.id, &draft).unwrap(),
        ProjectBatchSave::Refused { .. }
    ));
    assert_eq!(bytes(&w.record(record.metadata.id)), before);
    assert_eq!(approval(&w, record.metadata.id), digest);
}

/// Review round 1: spelling variants that already coexist across layers
/// (whole-map replacement keeps them apart) are not a new editor error. Only
/// names a write introduces are checked against the other layers.
#[test]
fn existing_cross_layer_name_variants_do_not_block_settings_or_unrelated_saves() {
    use serde_json::json;
    let w = World::new("command::project::editor::existing_cross_layer_name_variants_do_not_block_settings_or_unrelated_saves");
    let global = awman::data::config::file::global_config_path(&w.env).unwrap();
    let mut doc: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&global).unwrap()).unwrap();
    doc["agents"]["flags"] = json!({"my-agent": ["--global"]});
    std::fs::write(&global, doc.to_string()).unwrap();
    std::fs::create_dir_all(w.api.join(".awman")).unwrap();
    std::fs::write(
        w.api.join(".awman/config.json"),
        json!({"agents":{"flags":{"my_agent":["--repo"]}}}).to_string(),
    )
    .unwrap();
    let record = w.create("Shop", SetupSource::PrimaryRepo);
    let owner = Owner::new(&w);
    let ops = owner.ops(&w);
    let editor = ProjectEditor::new(&ops);
    let baseline = editor.open(record.metadata.id).unwrap();
    assert_eq!(baseline.settings_error, None);
    assert!(baseline
        .config
        .iter()
        .any(|r| r.key == "agents.flags.my_agent"));
    let mut draft = candidate_from_baseline(&baseline);
    draft.config = vec![CandidateConfigChange::Set {
        key: "workflows.dynamic.guidance".into(),
        value: json!(["Plan first, then implement"]),
    }];
    let preview = editor.preview(record.metadata.id, &draft).unwrap();
    assert!(preview.ok, "{:?}", preview.issues);
    assert!(editor.save(record.metadata.id, &draft).unwrap().is_saved());
    let baseline = editor.open(record.metadata.id).unwrap();
    let mut draft = candidate_from_baseline(&baseline);
    draft.config = vec![CandidateConfigChange::Set {
        key: "agents.flags.other".into(),
        value: json!(["--x"]),
    }];
    assert!(editor.preview(record.metadata.id, &draft).unwrap().ok);
    let before = bytes(&w.record(record.metadata.id));
    let mut draft = candidate_from_baseline(&baseline);
    std::fs::write(
        w.api.join(".awman/config.json"),
        json!({"agents":{"flags":{"my_agent":["--repo"], "fresh_one":["--r"]}}}).to_string(),
    )
    .unwrap();
    draft.config = vec![CandidateConfigChange::Set {
        key: "agents.flags.fresh-one".into(),
        value: json!(["--x"]),
    }];
    let preview = editor.preview(record.metadata.id, &draft).unwrap();
    assert!(
        !preview.ok,
        "a new project name colliding with a repo name is refused"
    );
    assert_eq!(bytes(&w.record(record.metadata.id)), before);
}

/// Review round 1: removing the last saved project member must leave a way
/// back to inheritance; the header can remove the whole local map override.
#[test]
fn a_project_map_override_can_be_removed_to_inherit_again() {
    use awman::data::config::config_json::config_field_json;
    use serde_json::json;
    let w = World::new(
        "command::project::editor::a_project_map_override_can_be_removed_to_inherit_again",
    );
    let global = awman::data::config::file::global_config_path(&w.env).unwrap();
    let mut doc: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&global).unwrap()).unwrap();
    doc["agents"]["flags"] = json!({"inherited": ["--global"]});
    std::fs::write(&global, doc.to_string()).unwrap();
    let record = w.create("Shop", SetupSource::Project);
    let owner = Owner::new(&w);
    let ops = owner.ops(&w);
    let editor = ProjectEditor::new(&ops);
    let baseline = editor.open(record.metadata.id).unwrap();
    let header = baseline
        .config
        .iter()
        .find(|r| r.key == "agents.flags")
        .unwrap();
    assert!(
        !header.meta.capabilities.remove_override,
        "nothing stored yet"
    );
    let mut draft = candidate_from_baseline(&baseline);
    draft.config = vec![CandidateConfigChange::Set {
        key: "agents.flags.mine".into(),
        value: json!(["--p"]),
    }];
    assert!(editor.save(record.metadata.id, &draft).unwrap().is_saved());
    let baseline = editor.open(record.metadata.id).unwrap();
    let header = baseline
        .config
        .iter()
        .find(|r| r.key == "agents.flags")
        .unwrap();
    assert!(header.meta.capabilities.remove_override);
    assert!(!header.settable);
    let mut draft = candidate_from_baseline(&baseline);
    draft.config = vec![CandidateConfigChange::Unset {
        key: "agents.flags".into(),
    }];
    let saved = editor.save(record.metadata.id, &draft).unwrap();
    assert!(saved.is_saved(), "{saved:?}");
    let stored = w.record(record.metadata.id).settings.to_value();
    assert_eq!(config_field_json(&stored, "agents.flags"), None);
    let baseline = editor.open(record.metadata.id).unwrap();
    assert_eq!(
        baseline
            .config
            .iter()
            .find(|r| r.key == "agents.flags.inherited")
            .unwrap()
            .effective_value,
        Some(json!(["--global"]))
    );
    // A header Set stays refused: headers are never settable leaves.
    let mut draft = candidate_from_baseline(&baseline);
    draft.config = vec![CandidateConfigChange::Set {
        key: "agents.flags".into(),
        value: json!({}),
    }];
    assert!(!editor.preview(record.metadata.id, &draft).unwrap().ok);
}

/// Review round 2: the review diff shows the stored list typed, like the
/// proposed value, so an entry containing a comma is not shown as two.
#[test]
fn review_changes_show_stored_lists_with_entry_boundaries() {
    use serde_json::json;
    let w = World::new(
        "command::project::editor::review_changes_show_stored_lists_with_entry_boundaries",
    );
    let record = w.create("Shop", SetupSource::Project);
    let owner = Owner::new(&w);
    let ops = owner.ops(&w);
    let editor = ProjectEditor::new(&ops);
    let mut draft = candidate_from_baseline(&editor.open(record.metadata.id).unwrap());
    draft.config = vec![CandidateConfigChange::Set {
        key: "workflows.dynamic.guidance".into(),
        value: json!(["Plan first, then implement"]),
    }];
    assert!(editor.save(record.metadata.id, &draft).unwrap().is_saved());
    let mut draft = candidate_from_baseline(&editor.open(record.metadata.id).unwrap());
    draft.config = vec![CandidateConfigChange::Set {
        key: "workflows.dynamic.guidance".into(),
        value: json!(["Plan first", "then implement"]),
    }];
    let preview = editor.preview(record.metadata.id, &draft).unwrap();
    assert!(preview.ok, "{:?}", preview.issues);
    let change = &preview.config_changes[0];
    assert_eq!(
        change.from.as_deref(),
        Some(r#"["Plan first, then implement"]"#)
    );
    assert_eq!(
        change.to.as_deref(),
        Some(r#"["Plan first","then implement"]"#)
    );
}

/// Review round 3: a draft that removes the map override and adds a member
/// keeps the member, independently of draft order.
#[test]
fn map_removal_and_member_additions_in_one_draft_keep_the_additions() {
    use awman::data::config::config_json::config_field_json;
    use serde_json::json;
    let w = World::new(
        "command::project::editor::map_removal_and_member_additions_in_one_draft_keep_the_additions",
    );
    let record = w.create("Shop", SetupSource::Project);
    let owner = Owner::new(&w);
    let ops = owner.ops(&w);
    let editor = ProjectEditor::new(&ops);
    let mut draft = candidate_from_baseline(&editor.open(record.metadata.id).unwrap());
    draft.config = vec![CandidateConfigChange::Set {
        key: "agents.flags.old".into(),
        value: json!(["--old"]),
    }];
    assert!(editor.save(record.metadata.id, &draft).unwrap().is_saved());
    let mut draft = candidate_from_baseline(&editor.open(record.metadata.id).unwrap());
    draft.config = vec![
        CandidateConfigChange::Set {
            key: "agents.flags.new".into(),
            value: json!(["--a,b"]),
        },
        CandidateConfigChange::Unset {
            key: "agents.flags".into(),
        },
    ];
    assert!(editor.save(record.metadata.id, &draft).unwrap().is_saved());
    assert_eq!(
        config_field_json(
            &w.record(record.metadata.id).settings.to_value(),
            "agents.flags"
        ),
        Some(&json!({"new": ["--a,b"]}))
    );
}
