//! The squad database is on a full disk: SQLite itself refuses to grow it. The
//! scheduler goes on, the user sees how each run ended and why it is not
//! recorded, and everything is written once there is room again.
use super::*;
use crate::data::clock::{Clock, ManualClock};
use crate::data::fs::{MountScope, TaskStatus};
use crate::data::ids::TaskId;
use awman_test_support::{TestCase, TestSandbox};
use awman_time::TimeZone;
use rusqlite::Connection;

const NO_SPACE: &str = "no space left on device";

#[derive(Clone)]
struct Database(Arc<Mutex<Connection>>);
impl Database {
    /// From here on the file cannot grow; SQLite rounds the limit up to what
    /// is in use.
    fn fill(&self) {
        self.pragma(1);
    }
    fn free(&self) {
        self.pragma(1_000_000);
    }
    fn pragma(&self, pages: u32) {
        let conn = self.0.lock().unwrap();
        conn.query_row(&format!("PRAGMA max_page_count = {pages}"), [], |_| Ok(()))
            .unwrap();
    }
    fn run_statuses(&self) -> Vec<String> {
        let conn = self.0.lock().unwrap();
        let mut rows = conn.prepare("SELECT status FROM squad_runs").unwrap();
        let rows = rows.query_map([], |row| row.get(0)).unwrap();
        rows.collect::<Result<_, _>>().unwrap()
    }
}

/// Fails every run with an error that needs new database pages.
struct Failing {
    database: Database,
    fill: bool,
    calls: Mutex<usize>,
}
#[async_trait::async_trait]
impl TaskEvaluator for Failing {
    async fn evaluate(&self, _: EvaluationRequest) -> EvaluationOutcome {
        *self.calls.lock().unwrap() += 1;
        if self.fill {
            self.database.fill();
        }
        EvaluationOutcome::Failed {
            error: format!("the step failed: {}", "x".repeat(50_000)),
            reason: None,
        }
    }
}

struct Fixture {
    sandbox: TestSandbox,
    database: Database,
    store: Arc<TaskStore>,
    clock: Arc<ManualClock>,
    evaluator: Arc<Failing>,
    scheduler: SquadScheduler,
}
impl Fixture {
    fn new(test: &'static str, fill_during_run: bool) -> Self {
        let sandbox = TestSandbox::for_test(TestCase::component(test));
        let conn = Connection::open(sandbox.work().join("squad.db")).unwrap();
        let database = Database(Arc::new(Mutex::new(conn)));
        let store = Arc::new(TaskStore::from_connection(database.0.clone()));
        store.migrate().unwrap();
        let clock = Arc::new(ManualClock::new(
            Utc.with_ymd_and_hms(2026, 1, 1, 0, 0, 0).unwrap(),
        ));
        store
            .create(&Task {
                id: TaskId::new(),
                name: "nightly".into(),
                description: "evaluate".into(),
                repo_scope: sandbox.work().to_path_buf(),
                mount_scope: MountScope::Directory,
                overlays: vec![],
                interval_secs: 60,
                status: TaskStatus::Active,
                agent: None,
                model: None,
                backoff_until: None,
                created_at: clock.now_utc(),
                updated_at: clock.now_utc(),
                last_run_at: None,
                trigger_requested_at: None,
                last_run_status: None,
                last_run_phase: None,
                building_image: None,
                unmet_env: vec![],
                prerequisites: None,
            })
            .unwrap();
        let evaluator = Arc::new(Failing {
            database: database.clone(),
            fill: fill_during_run,
            calls: Mutex::new(0),
        });
        let env = EnvSnapshot::from_full_env(
            sandbox
                .env()
                .iter()
                .map(|(k, v)| {
                    (
                        k.to_string_lossy().into_owned(),
                        v.to_string_lossy().into_owned(),
                    )
                })
                .collect(),
        );
        let scheduler = SquadScheduler::new(
            store.clone(),
            SquadPaths::from_root(sandbox.awman_home()),
            evaluator.clone(),
            env,
        )
        .with_clock(clock.clone());
        Self {
            sandbox,
            database,
            store,
            clock,
            evaluator,
            scheduler,
        }
    }
    /// Close the database, then end the sandbox: Windows cannot remove a
    /// folder that holds an open SQLite file.
    fn finish(self) {
        let Self {
            sandbox,
            database,
            store,
            evaluator,
            scheduler,
            ..
        } = self;
        drop((scheduler, evaluator, store));
        let conn = Arc::try_unwrap(database.0).ok();
        let conn = conn.expect("something still holds the database");
        let closed = conn.into_inner().unwrap().close();
        closed.map_err(|(_, error)| error).unwrap();
        sandbox.finish();
    }
    fn calls(&self) -> usize {
        *self.evaluator.calls.lock().unwrap()
    }
    fn storage_error(&self) -> Option<String> {
        let status = self.scheduler.status.lock().unwrap();
        status.storage_error.clone()
    }
}

#[tokio::test]
async fn an_unrecorded_outcome_is_shown_and_saved_when_there_is_room() {
    let f = Fixture::new(
        "engine::squad::scheduler::disk_full_tests::an_unrecorded_outcome_is_shown_and_saved_when_there_is_room",
        true,
    );
    f.scheduler.evaluate_due().await;

    // The database still says `running`; nobody who asks is told that.
    assert_eq!(f.database.run_statuses(), ["running"]);
    let task = f.store.get("nightly").unwrap().unwrap();
    assert_eq!(task.last_run_status, Some(RunStatus::Failed));
    let listed = f.store.list().unwrap();
    assert_eq!(listed[0].last_run_status, Some(RunStatus::Failed));
    let run = f.store.runs_for("nightly", 10).unwrap().remove(0);
    assert_eq!(run.status, RunStatus::Failed);
    assert!(run.error.unwrap().starts_with("the step failed"));
    assert!(run.finished_at.is_some());
    assert_eq!(
        f.store.run_status(&run.id).unwrap(),
        Some(RunStatus::Failed)
    );
    assert!(f.store.running_run_for(&task.id).unwrap().is_none());
    let error = f.storage_error().expect("the status says why");
    assert!(error.contains(NO_SPACE), "{error}");

    // An explicit run request is told the same.
    let refused = f.store.start_run(&task.id, None, f.clock.now_utc());
    let refused = refused.unwrap_err().to_string();
    assert!(refused.contains(NO_SPACE), "{refused}");

    // Later ticks neither fail nor evaluate a task they cannot record.
    f.clock.advance(Duration::from_secs(3600));
    f.scheduler.evaluate_due().await;
    assert_eq!(f.calls(), 1);
    assert!(f.storage_error().unwrap().contains(NO_SPACE));

    f.database.free();
    f.scheduler.evaluate_due().await;
    assert_eq!(f.calls(), 2, "the task runs again once there is room");
    assert!(f.database.run_statuses().contains(&"failed".to_string()));
    f.finish();
}

#[tokio::test]
async fn a_run_that_cannot_be_opened_is_reported_and_retried() {
    let f = Fixture::new("engine::squad::scheduler::disk_full_tests::a_run_that_cannot_be_opened_is_reported_and_retried", false);
    f.database.fill();
    {
        // Use up what is left in the pages that are already allocated.
        let conn = f.database.0.lock().unwrap();
        let filler = "INSERT INTO squad_runs (id, task_id, status, started_at)
             SELECT lower(hex(randomblob(8))), id, 'failed', '' FROM squad_tasks";
        let error = std::iter::repeat_with(|| conn.execute(filler, []))
            .take(10_000)
            .find_map(Result::err)
            .expect("the database fills up");
        assert_eq!(
            error.sqlite_error_code(),
            Some(rusqlite::ErrorCode::DiskFull)
        );
    }
    f.scheduler.evaluate_due().await;
    assert_eq!(f.calls(), 0);
    let error = f.storage_error().expect("the status says why");
    assert!(error.contains(NO_SPACE), "{error}");
    let running = f.database.run_statuses();
    assert!(!running.contains(&"running".to_string()));

    f.database.free();
    f.scheduler.evaluate_due().await;
    assert_eq!(f.calls(), 1);
    assert_eq!(f.storage_error(), None);
    f.finish();
}
