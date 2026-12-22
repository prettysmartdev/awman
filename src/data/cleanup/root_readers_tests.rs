//! Tests for collecting the reference-root inventory from Layer 0 stores.

use super::root_readers::*;
use super::roots::*;
use crate::data::config::env::EnvSnapshot;
use crate::data::error::DataError;

fn ok() -> Result<(), DataError> {
    Ok(())
}

struct Fixed(RootSource, Result<Vec<RootEntry>, &'static str>);

impl RootReader for Fixed {
    fn source(&self) -> RootSource {
        self.0
    }

    fn read(&self, _check: RootCheck<'_>) -> Result<RootReading, DataError> {
        match &self.1 {
            Ok(entries) => Ok(RootReading {
                entries: entries.clone(),
                unknown_kinds: Vec::new(),
            }),
            Err(reason) => Err(DataError::Other((*reason).into())),
        }
    }
}

fn run(image: RootSource, id: &str) -> RootEntry {
    RootEntry::new(image, RootKind::WorkflowRun, [id], format!("owner of {id}"))
}

#[test]
fn a_failed_reader_makes_its_source_unknown_not_empty() {
    let readers: Vec<Box<dyn RootReader>> = RootSource::ALL
        .into_iter()
        .map(|source| -> Box<dyn RootReader> {
            if source == RootSource::Workflows {
                Box::new(Fixed(source, Err("state index is corrupt")))
            } else {
                Box::new(Fixed(source, Ok(Vec::new())))
            }
        })
        .collect();
    let refs: Vec<&dyn RootReader> = readers.iter().map(|r| r.as_ref()).collect();
    let roots = collect_roots(&refs, &mut ok);
    assert_eq!(
        roots.unknown_sources(),
        vec![(RootSource::Workflows, "state index is corrupt".to_string())]
    );
    assert!(matches!(
        roots.reference(RootKind::WorkflowRun, ["run-1"]),
        Reference::Unknown {
            source: RootSource::Workflows,
            ..
        }
    ));
    // A kind the failed source does not cover is unaffected.
    assert!(roots
        .reference(RootKind::OciArchive, ["sha256:1"])
        .is_unreferenced());
}

#[test]
fn a_source_nobody_read_stays_unknown() {
    let only = Fixed(RootSource::ContextPins, Ok(vec![]));
    let roots = collect_roots(&[&only], &mut ok);
    assert_eq!(
        roots.source_state(RootSource::ContextPins),
        SourceState::Complete
    );
    assert!(matches!(
        roots.reference(RootKind::WorkflowRun, ["run-1"]),
        Reference::Unknown { ref reason, .. } if reason == NOT_COLLECTED
    ));
}

#[test]
fn two_readers_of_one_source_must_both_succeed() {
    let good = Fixed(
        RootSource::Workflows,
        Ok(vec![run(RootSource::Workflows, "run-1")]),
    );
    let bad = Fixed(RootSource::Workflows, Err("repository unreadable"));
    for order in [[&good, &bad], [&bad, &good]] {
        let refs: Vec<&dyn RootReader> = order.iter().map(|r| *r as &dyn RootReader).collect();
        let roots = collect_roots(&refs, &mut ok);
        assert!(matches!(
            roots.source_state(RootSource::Workflows),
            SourceState::Unknown { .. }
        ));
        // What the good reader found still protects.
        assert!(matches!(
            roots.reference(RootKind::WorkflowRun, ["run-1"]),
            Reference::Referenced { .. }
        ));
    }
}

#[test]
fn an_interrupted_collection_leaves_the_rest_unknown() {
    let first = Fixed(RootSource::ContextPins, Ok(vec![]));
    let second = Fixed(RootSource::Workflows, Ok(vec![]));
    let mut calls = 0;
    let mut cancel_after_first = || {
        calls += 1;
        if calls > 1 {
            Err(DataError::Other("cancelled".into()))
        } else {
            Ok(())
        }
    };
    let roots = collect_roots(&[&first, &second], &mut cancel_after_first);
    assert_eq!(
        roots.source_state(RootSource::ContextPins),
        SourceState::Complete
    );
    assert_eq!(
        roots.source_state(RootSource::Workflows),
        SourceState::Unknown {
            reason: "cancelled".into()
        }
    );
}

fn private_env(sandbox: &awman_test_support::TestSandbox) -> EnvSnapshot {
    EnvSnapshot::with_overrides([
        (
            "AWMAN_HOME",
            sandbox.awman_home().to_string_lossy().into_owned(),
        ),
        ("HOME", sandbox.home().to_string_lossy().into_owned()),
    ])
}

#[test]
fn a_fresh_data_home_is_complete_and_empty() {
    let sandbox = awman_test_support::TestSandbox::new();
    let env = private_env(&sandbox);
    let db = SharedDatabase::open(&env);
    assert!(matches!(db, SharedDatabase::Absent));
    let repo = sandbox.root().join("src/web");
    let projects = ProjectRoots::new(env.clone(), Some(repo));
    let squad = SquadTaskRoots::new(env.clone(), db.clone());
    let leases = WorkerLeaseRoots::new(db);
    let pins = ContextPinRoots::new(env);
    let roots = collect_roots(&[&projects, &squad, &leases, &pins], &mut ok);
    for source in [
        RootSource::Projects,
        RootSource::SquadTasks,
        RootSource::WorkerLeases,
        RootSource::ContextPins,
    ] {
        assert_eq!(
            roots.source_state(source),
            SourceState::Complete,
            "{source:?}"
        );
    }
    // The invoking repository keeps its whole image family alive.
    for tag in ["awman-web:latest", "awman-web-claude:latest"] {
        assert!(
            matches!(
                roots.reference(RootKind::Image, [tag]),
                Reference::Referenced { .. }
            ),
            "{tag}"
        );
    }
    // Nothing was created by reading.
    assert!(!sandbox.awman_home().join("data").exists());
}

#[test]
fn an_unmigrated_legacy_database_is_unknown_and_untouched() {
    let sandbox = awman_test_support::TestSandbox::new();
    let env = private_env(&sandbox);
    let legacy = sandbox.awman_home().join("api");
    std::fs::create_dir_all(&legacy).expect("mkdir");
    let wal = legacy.join("awman.db-wal");
    std::fs::write(&wal, b"orphan").unwrap();
    assert!(matches!(
        SharedDatabase::open(&env),
        SharedDatabase::Unreadable(_)
    ));
    std::fs::remove_file(wal).unwrap();
    std::fs::write(legacy.join("awman.db"), b"not migrated").expect("write");
    let db = SharedDatabase::open(&env);
    assert!(matches!(db, SharedDatabase::Unreadable(_)));
    let leases = WorkerLeaseRoots::new(db.clone());
    let squad = SquadTaskRoots::new(env, db);
    let roots = collect_roots(&[&leases, &squad], &mut ok);
    assert!(matches!(
        roots.source_state(RootSource::WorkerLeases),
        SourceState::Unknown { .. }
    ));
    assert!(matches!(
        roots.source_state(RootSource::SquadTasks),
        SourceState::Unknown { .. }
    ));
    assert_eq!(
        std::fs::read(legacy.join("awman.db")).expect("read"),
        b"not migrated"
    );
}

#[test]
fn an_unreadable_project_makes_projects_unknown() {
    let sandbox = awman_test_support::TestSandbox::new();
    let env = private_env(&sandbox);
    // `projects` exists but is not a directory: nothing can be established.
    std::fs::create_dir_all(sandbox.awman_home()).expect("mkdir");
    std::fs::write(sandbox.awman_home().join("projects"), b"").expect("write");
    let projects = ProjectRoots::new(env, None);
    let roots = collect_roots(&[&projects], &mut ok);
    assert!(matches!(
        roots.source_state(RootSource::Projects),
        SourceState::Unknown { .. }
    ));
}
