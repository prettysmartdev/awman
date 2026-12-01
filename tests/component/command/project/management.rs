//! CLI `project create|list|show|edit|approve|delete` journeys (WI 0118).
//!
//! Sandboxes are named `command::project::management::<test name>`.
//!
//! Every command runs through `Dispatch` as a local CLI invocation, over a
//! private awman home and private repositories. Nothing starts a runtime.
use super::journeys::{shared, World};
use awman::command::commands::api_server::event_bus::EventBus;
use awman::command::dispatch::catalogue::FrontendKind;
use awman::command::dispatch::{CommandOutcome, Dispatch, Engines};
use awman::command::error::CommandError;
use awman::command::project::management::ProjectManageView;
use awman::data::project::approval::{ApprovedBaseline, ProjectApprovalStore};
use awman::data::project::*;
use awman::frontend::api::command_frontend::ApiDispatchFrontend;
use serde_json::Value;

/// Run `project <leaf> args...` as the local CLI does; return the typed view.
pub(super) async fn project(
    w: &World,
    leaf: &str,
    args: &[&str],
) -> Result<ProjectManageView, CommandError> {
    run_as(w, leaf, args, None).await
}

pub(super) async fn run_as(
    w: &World,
    leaf: &str,
    args: &[&str],
    roots: Option<Vec<std::path::PathBuf>>,
) -> Result<ProjectManageView, CommandError> {
    let session = shared(w.default_session(&w.api));
    let engines = Engines::for_env(w.env.clone()).unwrap();
    let bus = EventBus::new(256);
    let args: Vec<String> = args.iter().map(|a| a.to_string()).collect();
    let command = format!("project {leaf}");
    let frontend =
        ApiDispatchFrontend::for_frontend(&command, &args, bus.sender(), FrontendKind::Cli)
            .deferring_done();
    let outcome = Dispatch::new(frontend, session, engines)
        .with_project_roots(roots)
        .run_command(&["project", leaf])
        .await?;
    match outcome {
        CommandOutcome::ProjectManage(outcome) => Ok(outcome.view.expect("a typed view")),
        other => panic!("unexpected outcome {other:?}"),
    }
}

fn code(e: &CommandError) -> &str {
    e.code()
}

fn project_named<'a>(
    view: &'a ProjectManageView,
    name: &str,
) -> &'a awman::data::frontend_protocol::ProjectViewWire {
    let ProjectManageView::List { projects } = view else {
        panic!("a list: {view:?}");
    };
    projects
        .projects
        .iter()
        .find(|p| p.name == name)
        .unwrap_or_else(|| panic!("{name} listed: {projects:?}"))
}

/// Rewrite the project file's `project` section out of band, the way an
/// agent with the setup mount or a hand edit would.
pub(super) fn edit_out_of_band(record: &ProjectRecord, edit: impl FnOnce(&mut Value)) {
    let text = std::fs::read_to_string(&record.config_path).unwrap();
    let mut doc: Value = serde_json::from_str(&text).unwrap();
    edit(&mut doc["project"]);
    std::fs::write(
        &record.config_path,
        serde_json::to_string_pretty(&doc).unwrap(),
    )
    .unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn a_local_owner_manages_a_project_from_create_to_delete_without_raw_api() {
    let w = World::new(
        "command::project::management::a_local_owner_manages_a_project_from_create_to_delete_without_raw_api",
    );
    let api = format!("api={}", w.api.display());
    let web = format!("web={}", w.web.display());
    let created = project(&w, "create", &["Shop", "--repo", &api, "--repo", &web])
        .await
        .unwrap();
    let ProjectManageView::Created { project: shop } = created else {
        panic!("created");
    };
    assert_eq!(shop.repos.len(), 2);
    assert!(shop.repos[0].is_primary);

    let listed = project(&w, "list", &[]).await.unwrap();
    assert_eq!(project_named(&listed, "Shop").id, shop.id);

    let ProjectManageView::Show {
        project: shown,
        review,
        ..
    } = project(&w, "show", &["Shop"]).await.unwrap()
    else {
        panic!("show");
    };
    assert_eq!(shown.revision, shop.revision);
    assert!(review.is_none(), "an approved project needs no review");

    // A rename plus a removal is one save; the identity, folder and the
    // remaining slug are unchanged, and the result is approved.
    let before = w.record(shop.id);
    let ProjectManageView::Edited {
        project: edited,
        preview,
    } = project(
        &w,
        "edit",
        &["Shop", "--name", "Store", "--remove-repo", "web"],
    )
    .await
    .unwrap()
    else {
        panic!("edited");
    };
    assert_eq!(edited.id, shop.id);
    assert_eq!(edited.name, "Store");
    assert_eq!(edited.repos.len(), 1);
    assert_eq!(preview.metadata_changes.len(), 2, "{preview:?}");
    let after = w.record(shop.id);
    assert_eq!(after.dir, before.dir);
    assert_eq!(after.status, ProjectStatus::Ready);
    // Selecting by ID still works after the rename.
    let by_id = project(&w, "show", &[&shop.id.to_string()]).await.unwrap();
    assert!(matches!(by_id, ProjectManageView::Show { project, .. } if project.name == "Store"));

    // Deletion first shows what it removes and that repositories remain.
    let ProjectManageView::DeletePlan {
        project_dir,
        repositories,
        ..
    } = project(&w, "delete", &["Store"]).await.unwrap()
    else {
        panic!("plan");
    };
    assert_eq!(project_dir, after.dir.display().to_string());
    assert_eq!(repositories.len(), 1);
    assert!(after.dir.is_dir(), "nothing is deleted without --yes");
    let deleted = project(&w, "delete", &["Store", "--yes"]).await.unwrap();
    assert!(matches!(deleted, ProjectManageView::Deleted { .. }));
    assert!(!after.dir.exists());
    assert!(w.api.is_dir() && w.web.is_dir(), "repositories remain");
    let err = project(&w, "show", &["Store"]).await.unwrap_err();
    assert_eq!(code(&err), "project_not_found");
}

#[tokio::test(flavor = "multi_thread")]
async fn an_out_of_band_edit_is_repaired_only_by_a_reviewed_explicit_approval() {
    let w = World::new(
        "command::project::management::an_out_of_band_edit_is_repaired_only_by_a_reviewed_explicit_approval",
    );
    let record = w.create("Shop", SetupSource::PrimaryRepo);
    let web = record.metadata.binding_by_slug("web").unwrap().id;
    edit_out_of_band(&record, |p| {
        p["primaryRepoId"] = Value::String(web.to_string());
        p["repos"][1]["mountScope"] = Value::String("directory".into());
        p["setupSource"] = Value::String("project".into());
    });
    assert_eq!(
        w.record(record.metadata.id).status,
        ProjectStatus::NeedsApproval
    );

    // `show` names exactly what changed against the private baseline.
    let ProjectManageView::Show { review, .. } = project(&w, "show", &["Shop"]).await.unwrap()
    else {
        panic!("show");
    };
    let review = review.expect("a project needing approval shows its review");
    assert_eq!(review.baseline, BindingDiffBaseline::Recorded);
    let kinds: Vec<_> = review
        .changes
        .iter()
        .map(|c| {
            serde_json::to_value(c).unwrap()["change"]
                .as_str()
                .unwrap()
                .to_string()
        })
        .collect();
    assert_eq!(
        kinds,
        [
            "mount_scope_changed",
            "primary_changed",
            "setup_source_changed"
        ]
    );
    assert_eq!(review.current.len(), 2);

    // An edit never approves the changed base.
    let err = project(&w, "edit", &["Shop", "--name", "Renamed"])
        .await
        .unwrap_err();
    assert_eq!(code(&err), "project_needs_approval");
    assert_eq!(
        w.record(record.metadata.id).status,
        ProjectStatus::NeedsApproval
    );

    // `approve` without --yes only reviews; a stale --revision changes nothing.
    let reviewed = project(&w, "approve", &["Shop"]).await.unwrap();
    assert!(matches!(reviewed, ProjectManageView::ApprovalReview { .. }));
    assert_eq!(
        w.record(record.metadata.id).status,
        ProjectStatus::NeedsApproval
    );
    let err = project(
        &w,
        "approve",
        &["Shop", "--yes", "--revision", record.revision.as_str()],
    )
    .await
    .unwrap_err();
    assert_eq!(code(&err), "project_revision_conflict");
    assert_eq!(
        w.record(record.metadata.id).status,
        ProjectStatus::NeedsApproval
    );

    let approved = project(&w, "approve", &["Shop", "--yes"]).await.unwrap();
    assert!(matches!(approved, ProjectManageView::Approved { .. }));
    let repaired = w.record(record.metadata.id);
    assert_eq!(repaired.status, ProjectStatus::Ready);
    assert_eq!(repaired.metadata.primary_repo_id, web);
    // The new approval records the approved bytes as the next baseline.
    let baseline = ProjectApprovalStore::from_env(&w.env)
        .unwrap()
        .approved_baseline(record.metadata.id)
        .unwrap()
        .unwrap();
    assert!(
        matches!(&baseline, ApprovedBaseline::Recorded { metadata, .. } if **metadata == repaired.metadata)
    );
    let err = project(&w, "approve", &["Shop", "--yes"])
        .await
        .unwrap_err();
    assert_eq!(code(&err), "project_already_approved");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_legacy_digest_only_approval_shows_every_current_binding_and_no_invented_diff() {
    let w = World::new(
        "command::project::management::a_legacy_digest_only_approval_shows_every_current_binding_and_no_invented_diff",
    );
    let record = w.create("Shop", SetupSource::PrimaryRepo);
    // An approval written before baselines existed: digest only.
    let approvals = awman::data::fs::data_paths::data_home(&w.env)
        .unwrap()
        .join("project-approvals.json");
    let mut store: Value =
        serde_json::from_str(&std::fs::read_to_string(&approvals).unwrap()).unwrap();
    store["records"][record.metadata.id.to_string()]
        .as_object_mut()
        .unwrap()
        .remove("baseline");
    std::fs::write(&approvals, serde_json::to_string(&store).unwrap()).unwrap();
    // Unchanged metadata keeps working exactly as before.
    assert_eq!(w.record(record.metadata.id).status, ProjectStatus::Ready);

    edit_out_of_band(&record, |p| {
        p["repos"].as_array_mut().unwrap().remove(1);
    });
    let ProjectManageView::Show { review, .. } = project(&w, "show", &["Shop"]).await.unwrap()
    else {
        panic!("show");
    };
    let review = review.unwrap();
    assert!(review.previous_unavailable());
    assert_eq!(review.baseline, BindingDiffBaseline::LegacyUnavailable);
    assert!(
        review.changes.is_empty(),
        "never an invented empty or partial diff"
    );
    assert_eq!(review.current.len(), 1, "every current binding is listed");
    assert_eq!(
        LEGACY_BASELINE_NOTICE,
        "previous binding details unavailable"
    );

    // Explicit approval still works and records a baseline from now on.
    project(&w, "approve", &["Shop", "--yes"]).await.unwrap();
    let baseline = ProjectApprovalStore::from_env(&w.env)
        .unwrap()
        .approved_baseline(record.metadata.id)
        .unwrap()
        .unwrap();
    assert!(matches!(baseline, ApprovedBaseline::Recorded { .. }));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_copied_uuid_or_name_cannot_shadow_the_approved_project() {
    let w = World::new(
        "command::project::management::a_copied_uuid_or_name_cannot_shadow_the_approved_project",
    );
    let shop = w.create("Shop", SetupSource::PrimaryRepo);
    // A second folder claiming Shop's UUID (a copy) stays unapproved.
    let copy = shop.dir.with_file_name("shop-copy");
    std::fs::create_dir(&copy).unwrap();
    std::fs::copy(&shop.config_path, copy.join("config.json")).unwrap();
    let ProjectManageView::Show { project: shown, .. } =
        project(&w, "show", &[&shop.metadata.id.to_string()])
            .await
            .unwrap()
    else {
        panic!("show");
    };
    assert_eq!(shown.dir_name, shop.dir_name.to_string());
    let ProjectManageView::List { projects } = project(&w, "list", &[]).await.unwrap() else {
        panic!("list");
    };
    assert_eq!(projects.projects.len(), 1);
    assert!(projects.malformed.iter().any(|m| m.dir_name == "shop-copy"));
    std::fs::remove_dir_all(&copy).unwrap();

    // A second project cannot take Shop's name by a typed edit.
    let other = project(
        &w,
        "create",
        &[
            "Other",
            "--directory",
            &w.s.work().join("plain").tap_mkdir(),
        ],
    )
    .await
    .unwrap();
    let ProjectManageView::Created { project: other } = other else {
        panic!("created");
    };
    let err = project(&w, "edit", &[&other.id.to_string(), "--name", "shop"])
        .await
        .unwrap_err();
    assert_eq!(code(&err), "project_name_conflict");
    let err = project(&w, "create", &["SHOP", "--repo", w.web.to_str().unwrap()])
        .await
        .unwrap_err();
    assert_eq!(code(&err), "project_name_conflict");
}

#[tokio::test(flavor = "multi_thread")]
async fn management_commands_are_refused_without_local_owner_authority() {
    let w = World::new(
        "command::project::management::management_commands_are_refused_without_local_owner_authority",
    );
    w.create("Shop", SetupSource::PrimaryRepo);
    let roots = Some(vec![w.api.clone(), w.web.clone()]);
    for (leaf, args) in [
        ("list", vec![]),
        ("show", vec!["Shop"]),
        ("approve", vec!["Shop", "--yes"]),
        ("delete", vec!["Shop", "--yes"]),
        ("edit", vec!["Shop", "--name", "X"]),
    ] {
        let err = run_as(&w, leaf, &args, roots.clone()).await.unwrap_err();
        assert_eq!(code(&err), "project_binding_unauthorized", "{leaf}");
    }
    assert!(w.store().find_by_name("Shop").is_ok());
}

trait TapMkdir {
    fn tap_mkdir(self) -> String;
}
impl TapMkdir for std::path::PathBuf {
    fn tap_mkdir(self) -> String {
        std::fs::create_dir_all(&self).unwrap();
        self.canonicalize().unwrap().display().to_string()
    }
}
