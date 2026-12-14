//! Owner-aware reconciliation of crashed project uses (WI 0118).
//! Sandboxes are named `command::project::lease_reconcile::<test name>`.

use super::journeys::World;
use awman::command::project::{
    lease_reconcile::LeaseReconciler,
    ops::{ProjectEdit, ProjectOperations},
    session::BindingAuthorizer,
};
use awman::data::project::{ProjectUseOwner, ProjectUseRecord};
use awman::engine::container::runtime::ContainerRuntime;
use awman::engine::git::GitEngine;
use std::sync::Arc;

/// The endpoint identity of the fake Docker daemon these tests talk to.
pub(crate) const DAEMON_A: &str = "docker:daemon-a";

/// A marker as a crashed process leaves it: written, with no lock held.
pub(crate) fn crashed_use(
    world: &World,
    project: awman::data::project::ProjectId,
    owner: ProjectUseOwner,
) -> (ProjectUseRecord, std::path::PathBuf) {
    // A launching owner records the endpoint its containers run on (the
    // fake Docker daemon below reports `daemon-a`).
    let runtime = match owner {
        ProjectUseOwner::Operation(_) | ProjectUseOwner::WritableSetup(_) => None,
        _ => Some(DAEMON_A.to_string()),
    };
    world.docker.on(&["info"]).stdout("daemon-a\n");
    let record = ProjectUseRecord {
        version: 1,
        id: uuid::Uuid::new_v4(),
        project_id: project,
        owner,
        runtime,
    };
    let path = world
        .s
        .awman_home()
        .join("project-leases")
        .join(project.to_string())
        .join(format!("{}.json", record.id));
    awman::data::fs::private_files::write_private_json_atomic(&path, &record, || Ok(())).unwrap();
    (record, path)
}

pub(crate) fn crashed_session(
    world: &World,
    project: awman::data::project::ProjectId,
) -> (ProjectUseRecord, std::path::PathBuf) {
    crashed_use(
        world,
        project,
        ProjectUseOwner::Session(awman::data::session::SessionId::new()),
    )
}

pub(crate) fn reconciler(world: &World) -> LeaseReconciler {
    LeaseReconciler::new(
        &world.env,
        Arc::new(ContainerRuntime::docker_in(world.env.clone())),
    )
    .unwrap()
}

#[test]
fn matching_container_and_unqueryable_runtime_keep_the_marker() {
    for (name, output, exit) in [("live", "container-id\n", 0), ("unknown", "", 1)] {
        let world = World::new(if name == "live" {
            "command::project::lease_reconcile::live"
        } else {
            "command::project::lease_reconcile::unknown"
        });
        let project = world.create("Lease", awman::data::project::SetupSource::PrimaryRepo);
        let (marker, path) = crashed_session(&world, project.metadata.id);
        world.docker.on(&["ps"]).stdout(output).exit(exit);
        let report = awman::command::project::lease_reconcile::ProjectUseReconciler::reconcile(
            &reconciler(&world),
            project.metadata.id,
        );
        assert!(
            report.has_unreconciled(),
            "{name} runtime must block recovery"
        );
        assert!(path.exists());
        assert_eq!(report.uses[0].record, marker);
    }
}

#[test]
fn successful_reconciliation_allows_edit_and_delete_without_manual_marker_removal() {
    let world = World::new("lease-reconcile-edit-delete");
    let project = world.create("Before", awman::data::project::SetupSource::PrimaryRepo);
    let (marker, path) = crashed_session(&world, project.metadata.id);
    world.docker.on(&["ps"]).stdout("");
    let reconciler = reconciler(&world);
    let git = GitEngine::with_env(world.env.clone());
    let store = world.store();
    let ops = ProjectOperations::new(&store, &git, &world.env, BindingAuthorizer::LocalOwner)
        .with_reconciler(&reconciler);
    let renamed = ops
        .edit(
            project.metadata.id,
            &project.revision,
            ProjectEdit::Rename {
                name: "After".into(),
            },
        )
        .unwrap();
    assert!(!path.exists(), "the inspected exact marker is removed");
    assert_eq!(renamed.record.metadata.name.to_string(), "After");
    ops.delete(project.metadata.id, &renamed.record.revision)
        .unwrap();
    assert!(store.find(project.metadata.id).is_err());
    assert_eq!(marker.project_id, project.metadata.id);
}

#[test]
fn every_kind_of_crashed_use_clears_once_the_runtime_proves_absence() {
    let world = World::new("command::project::lease_reconcile::every_kind_of_crashed_use_clears");
    let project = world.create("Lease", awman::data::project::SetupSource::Project);
    let id = project.metadata.id;
    // A crashed writable-setup audit or authoring run leaves more than a
    // session marker; none may need manual deletion.
    let markers: Vec<_> = [
        ProjectUseOwner::Session(awman::data::session::SessionId::new()),
        ProjectUseOwner::WritableSetup(uuid::Uuid::new_v4()),
        ProjectUseOwner::Operation(uuid::Uuid::new_v4()),
        ProjectUseOwner::Invocation(uuid::Uuid::new_v4()),
        ProjectUseOwner::Job("job".into()),
    ]
    .into_iter()
    .map(|owner| crashed_use(&world, id, owner).1)
    .collect();
    world.docker.on(&["ps"]).stdout("");
    let git = GitEngine::with_env(world.env.clone());
    let store = world.store();
    let reconciler = reconciler(&world);
    let ops = ProjectOperations::new(&store, &git, &world.env, BindingAuthorizer::LocalOwner)
        .with_reconciler(&reconciler);
    // Opening the editor is enough to clear them, so a save is possible.
    let baseline = awman::command::project::editor::ProjectEditor::new(&ops)
        .open(id)
        .unwrap();
    assert!(markers.iter().all(|path| !path.exists()));
    assert!(baseline
        .actions
        .is_available(awman::data::project::ProjectManagementAction::EditMetadata));
    ops.delete(id, &project.revision).unwrap();
}

/// Review finding H2: an absence proof is accepted only from the endpoint the
/// marker recorded. Another daemon (or a launch whose endpoint was never
/// identified) keeps the marker, and deletion stays blocked.
#[test]
fn a_marker_from_another_runtime_endpoint_is_never_cleared() {
    let world = World::new("command::project::lease_reconcile::another_runtime_endpoint");
    let project = world.create("Lease", awman::data::project::SetupSource::PrimaryRepo);
    let id = project.metadata.id;
    let (_, other_daemon) = crashed_session(&world, id);
    let (_, unidentified) = crashed_use(
        &world,
        id,
        ProjectUseOwner::Invocation(uuid::Uuid::new_v4()),
    );
    // Strip the recorded endpoint from the second marker.
    let mut record: ProjectUseRecord =
        serde_json::from_slice(&std::fs::read(&unidentified).unwrap()).unwrap();
    record.runtime = None;
    awman::data::fs::private_files::write_private_json_atomic(&unidentified, &record, || Ok(()))
        .unwrap();
    // The current runtime is a different daemon with no labeled container.
    world.docker.on(&["info"]).stdout("daemon-b\n");
    world.docker.on(&["ps"]).stdout("");
    let report = awman::command::project::lease_reconcile::ProjectUseReconciler::reconcile(
        &reconciler(&world),
        id,
    );
    assert_eq!(report.uses.len(), 2);
    assert!(report.uses.iter().all(|u| u.blocked
        == Some(awman::data::project::reconcile::ReconcileBlocked::RuntimeUnqueryable)));
    assert!(other_daemon.exists() && unidentified.exists());
    let git = GitEngine::with_env(world.env.clone());
    let store = world.store();
    let reconciler = reconciler(&world);
    let ops = ProjectOperations::new(&store, &git, &world.env, BindingAuthorizer::LocalOwner)
        .with_reconciler(&reconciler);
    assert!(ops.delete(id, &project.revision).is_err());
    assert!(store.find(id).is_ok());
}

/// Review finding H3: the owner lock alone is not enough. A session a live
/// instance still lists keeps its marker; once that instance is gone the
/// marker clears.
#[test]
fn a_session_a_live_instance_still_lists_keeps_its_marker() {
    use awman::data::fs::data_paths::DataPaths;
    use awman::data::project::instance_state::{
        InstanceOwnerKey, InstanceProjectState, InstanceProjectStateStore,
    };
    let world = World::new("command::project::lease_reconcile::live_instance_session");
    let project = world.create("Lease", awman::data::project::SetupSource::PrimaryRepo);
    let id = project.metadata.id;
    let (marker, path) = crashed_session(&world, id);
    let ProjectUseOwner::Session(session) = marker.owner else {
        unreachable!()
    };
    let instances = InstanceProjectStateStore::new(&DataPaths::from_env(&world.env).unwrap());
    let owner = InstanceOwnerKey::new();
    let lock = instances.acquire_owner(&owner).unwrap();
    let mut state = InstanceProjectState::default();
    state.open.push(id);
    state.known.insert(id);
    state.membership.insert(
        session,
        awman::data::project::ProjectMembership {
            project_id: id,
            primary: project.metadata.primary_repo_id,
            subdir: None,
        },
    );
    instances.save(&owner, &state).unwrap();
    world.docker.on(&["ps"]).stdout("");
    let report = awman::command::project::lease_reconcile::ProjectUseReconciler::reconcile(
        &reconciler(&world),
        id,
    );
    assert_eq!(
        report.uses[0].blocked,
        Some(awman::data::project::reconcile::ReconcileBlocked::OwnerLive)
    );
    assert!(path.exists());
    // The instance exits (its owner lock is released): the marker clears.
    drop(lock);
    let report = awman::command::project::lease_reconcile::ProjectUseReconciler::reconcile(
        &reconciler(&world),
        id,
    );
    assert!(!report.has_unreconciled(), "{report:?}");
    assert!(!path.exists());
}

/// Review finding L5: recovery is owner-local. A non-owner (API-key) caller
/// opening the editor neither inspects the runtime nor removes a marker.
#[test]
fn an_api_key_editor_read_never_reconciles() {
    let world = World::new("command::project::lease_reconcile::api_key_read_never_reconciles");
    let project = world.create("Lease", awman::data::project::SetupSource::PrimaryRepo);
    let id = project.metadata.id;
    let (_, path) = crashed_session(&world, id);
    world.docker.on(&["ps"]).stdout("");
    let git = GitEngine::with_env(world.env.clone());
    let store = world.store();
    let reconciler = reconciler(&world);
    let policy = awman::command::session_create::SessionCreatePolicy::new(
        vec![world.s.work().to_path_buf()],
        world.s.work().join("clones"),
    );
    let api_key = BindingAuthorizer::ApiPolicy {
        policy: &policy,
        git: &git,
    };
    let ops =
        ProjectOperations::new(&store, &git, &world.env, api_key).with_reconciler(&reconciler);
    let _ = awman::command::project::editor::ProjectEditor::new(&ops).open(id);
    assert!(path.exists());
    assert!(world.docker.calls().iter().all(|c| c.argv[0] != "ps"));
}
