//! Uncertain or live crashed uses keep deletion blocked (WI 0118).
//! Sandboxes are named `security::project::lease_reconcile::<test name>`.

use crate::command::project::{
    journeys::World,
    lease_reconcile::{crashed_session, crashed_use, reconciler},
};
use awman::command::project::{
    actions::{ProjectActions, ProjectUseState},
    editor::{candidate_from_baseline, ProjectEditor},
    lease_reconcile::ProjectUseReconciler,
    ops::ProjectOperations,
    session::BindingAuthorizer,
};
use awman::data::project::{
    reconcile::ReconcileBlocked, ProjectActionUnavailable, ProjectBatchSave, ProjectLeaseStore,
    ProjectManagementAction, ProjectUseOwner, SetupSource,
};
use awman::engine::git::GitEngine;

#[test]
fn a_live_owner_keeps_every_marker_and_is_never_inspected_away() {
    let world = World::new("security::project::lease_reconcile::live_owner");
    let project = world.create("Lease", SetupSource::PrimaryRepo);
    let id = project.metadata.id;
    let (_dead, dead_path) = crashed_session(&world, id);
    let leases = ProjectLeaseStore::from_env(&world.env).unwrap();
    let live = leases.acquire_use(id).unwrap();
    // The runtime reports nothing, which must not be enough while the project
    // is still held.
    world.docker.on(&["ps"]).stdout("");
    let report = reconciler(&world).reconcile(id);
    assert_eq!(report.uses.len(), 2);
    assert!(report
        .uses
        .iter()
        .all(|u| u.blocked == Some(ReconcileBlocked::OwnerLive)));
    assert!(report.uses.iter().all(|u| u.recovery_hint.is_some()));
    assert!(dead_path.exists());
    assert!(!world.docker.calls().iter().any(|c| c.argv[0] == "ps"));
    let git = GitEngine::with_env(world.env.clone());
    let store = world.store();
    let reconciler = reconciler(&world);
    let ops = ProjectOperations::new(&store, &git, &world.env, BindingAuthorizer::LocalOwner)
        .with_reconciler(&reconciler);
    assert!(ops.delete(id, &project.revision).is_err());
    assert!(store.find(id).is_ok());
    drop(live);
}

#[test]
fn a_surviving_container_blocks_save_and_delete_and_is_shown_as_unreconciled() {
    let world = World::new("security::project::lease_reconcile::surviving_container");
    let project = world.create("Lease", SetupSource::Project);
    let id = project.metadata.id;
    let (_, writable) = crashed_use(
        &world,
        id,
        ProjectUseOwner::WritableSetup(uuid::Uuid::new_v4()),
    );
    world.docker.on(&["ps"]).stdout("still-here\n");
    let git = GitEngine::with_env(world.env.clone());
    let store = world.store();
    let reconciler = reconciler(&world);
    let ops = ProjectOperations::new(&store, &git, &world.env, BindingAuthorizer::LocalOwner)
        .with_reconciler(&reconciler);
    let editor = ProjectEditor::new(&ops);
    let baseline = editor.open(id).unwrap();
    let mut candidate = candidate_from_baseline(&baseline);
    candidate.metadata.name = "Renamed".into();
    assert!(matches!(
        editor.save(id, &candidate).unwrap(),
        ProjectBatchSave::Refused { .. }
    ));
    assert!(ops.delete(id, &project.revision).is_err());
    assert!(writable.exists());
    assert_eq!(store.find(id).unwrap().revision, project.revision);

    // The action projection names the crash, not a live tab.
    let record = store.find(id).unwrap();
    let uses = ProjectUseState::from_leases(store.leases(), &record);
    assert_eq!(uses.unreconciled, 1);
    let actions = ProjectActions::for_authorizer(&BindingAuthorizer::LocalOwner)
        .with_leases(store.leases())
        .project(&record);
    assert_eq!(
        actions
            .get(ProjectManagementAction::Delete)
            .and_then(|a| a.unavailable),
        Some(ProjectActionUnavailable::UnreconciledUse)
    );
}

#[test]
fn an_observer_never_reconciles_markers() {
    let world = World::new("security::project::lease_reconcile::observer");
    let project = world.create("Lease", SetupSource::PrimaryRepo);
    let id = project.metadata.id;
    let (_, path) = crashed_session(&world, id);
    world.docker.on(&["ps"]).stdout("");
    let git = GitEngine::with_env(world.env.clone());
    let store = world.store();
    let reconciler = reconciler(&world);
    let ops = ProjectOperations::new(&store, &git, &world.env, BindingAuthorizer::LocalOwner)
        .with_reconciler(&reconciler)
        .as_observer(true);
    ProjectEditor::new(&ops).open(id).unwrap();
    assert!(ops.delete(id, &project.revision).is_err());
    assert!(path.exists());
}
