//! API session payloads, over a real private database.

use std::path::PathBuf;
use std::sync::Arc;

use awman_test_support::fixtures::RepoBuilder;
use awman_test_support::{TestCase, TestSandbox};

use super::*;
use crate::data::command_status::CommandStatus;
use crate::data::fs::DataPaths;
use crate::engine::cleanup::worktrees::testing::{
    assert_kept, assert_path_eligibility, assert_path_removal, assert_retained, candidate, inputs,
    request,
};

const AT: &str = "2026-01-01T00:00:00Z";

macro_rules! sandbox {
    ($name:literal) => {
        TestSandbox::for_test(TestCase::component(concat!(
            "engine::cleanup::api_sessions::tests::",
            $name
        )))
    };
}

struct Fixture {
    inputs: RootInputs,
    paths: ApiPaths,
    db: Arc<SqliteSessionStore>,
    source: ApiSessionCleanup,
}

impl Fixture {
    fn new(s: &TestSandbox) -> Self {
        let inputs = inputs(s, None);
        let paths = ApiPaths::from_env(&inputs.env).unwrap();
        let db = DataPaths::from_env(&inputs.env)
            .unwrap()
            .open_session_store(paths.root())
            .unwrap();
        Self {
            source: ApiSessionCleanup::with_inputs(inputs.clone()).unwrap(),
            db,
            paths,
            inputs,
        }
    }

    /// An open session with one finished command and its payload.
    fn session(&self) -> (String, String, PathBuf) {
        let id = WorkerSessionId::new().to_string();
        let command = format!("cmd-{id}");
        self.db.insert_session(&id, "/work", AT).unwrap();
        self.db
            .insert_command(&command, &id, "status", "[]", "log")
            .unwrap();
        self.db
            .update_command_finished(&command, CommandStatus::Done, Some(0), AT)
            .unwrap();
        let payload = self.payload(&id);
        (id, command, payload)
    }

    fn payload(&self, id: &str) -> PathBuf {
        let commands = self.paths.session_commands_dir(id).join("cmd");
        std::fs::create_dir_all(&commands).unwrap();
        std::fs::write(commands.join("output.log"), "log").unwrap();
        self.paths.session_dir(id)
    }

    fn close(&self, id: &str) {
        assert!(self.db.close_session(id, AT).unwrap());
    }

    fn execution(&self, command: &str, phase: &str, assurance: Option<&str>) {
        self.db
            .with_conn(|conn| {
                conn.execute(
                    "INSERT OR REPLACE INTO agent_executions \
                     (execution_id, command_id, attempt, owner_key, execution_ordinal, provider, \
                      runtime, profile_binding_json, native_start_mode, workspace_access, \
                      timeouts_json, launch_phase, created_at, ended_at, final_assurance_json) \
                     VALUES ('exe', ?1, 1, 'k', 1, 'claude', 'docker', '{}', 'default', \
                      'read_write', '{}', ?2, ?3, CASE ?2 WHEN 'ended' THEN ?3 END, ?4)",
                    rusqlite::params![command, phase, AT, assurance],
                )?;
                Ok(())
            })
            .unwrap();
    }

    fn candidate(&self, id: &str) -> CleanupCandidate {
        candidate(&self.source, &self.inputs, id)
    }

    fn remove(&self, candidate: &CleanupCandidate) -> RemovalOutcome {
        self.source
            .remove_by_identity(candidate, &request(&self.inputs))
    }
}

#[test]
fn an_ended_session_is_removed_and_a_live_one_kept() {
    let s = sandbox!("an_ended_session_is_removed_and_a_live_one_kept");
    let f = Fixture::new(&s);
    let (live, _, live_payload) = f.session();
    let (purged, _, purged_payload) = f.session();
    f.close(&purged);
    assert_eq!(f.db.delete_closed_sessions_older_than(24).unwrap().len(), 1);
    let (ended, _, ended_payload) = f.session();
    f.close(&ended);
    // Shared state beside the payloads is not a candidate.
    let shared = f.paths.sessions_dir().join("project-admission");
    std::fs::create_dir_all(&shared).unwrap();

    assert_eq!(
        f.source.inventory(&request(&f.inputs)).candidates.len(),
        3,
        "only session payloads are listed"
    );
    // An open session also holds the checkout and image it runs in.
    let roots = request(&f.inputs).roots;
    let tag = crate::data::image_tags::project_image_tag(Path::new("/work"));
    for (kind, key) in [
        (RootKind::Worktree, "/work"),
        (RootKind::Image, tag.as_str()),
    ] {
        assert!(matches!(
            roots.reference(kind, [key]),
            Reference::Referenced { .. }
        ));
    }
    let candidate = f.candidate(&live);
    assert!(!candidate.is_eligible());
    assert_kept(f.remove(&candidate), RetainKind::Referenced, "");
    for (id, payload) in [(&ended, &ended_payload), (&purged, &purged_payload)] {
        let candidate = f.candidate(id);
        assert_path_eligibility(&candidate);
        assert!(payload.exists(), "inventory is read-only");
        assert_path_removal(f.remove(&candidate), payload);
        if cfg!(unix) {
            assert_eq!(f.remove(&candidate), RemovalOutcome::AlreadyAbsent);
        } else {
            assert_path_removal(f.remove(&candidate), payload);
        }
    }
    assert!(live_payload.exists() && shared.exists());
    assert!(f.db.get_session(&ended).unwrap().is_some(), "the row stays");
}

#[test]
fn work_attached_to_an_ended_session_keeps_its_payload() {
    let s = sandbox!("work_attached_to_an_ended_session_keeps_its_payload");
    let f = Fixture::new(&s);
    let (id, command, payload) = f.session();
    f.close(&id);
    let reviewed = f.candidate(&id);
    assert_path_eligibility(&reviewed);
    let stale = request(&f.inputs);
    let kept = |detail: &str| {
        assert!(!f.candidate(&id).is_eligible());
        // The reviewed candidate with roots read before the change.
        assert_kept(
            f.source.remove_by_identity(&reviewed, &stale),
            RetainKind::Active,
            detail,
        );
        assert!(payload.exists());
    };

    f.db.update_command_started(&command, AT).unwrap();
    kept("commands have not finished");
    f.db.update_command_finished(&command, CommandStatus::Done, Some(0), AT)
        .unwrap();

    f.execution(&command, "running", None);
    kept("still attached");
    f.execution(
        &command,
        "ended",
        Some(r#"{"cleanup_status":"incomplete"}"#),
    );
    kept("still attached");
    f.execution(&command, "ended", Some(r#"{"cleanup_status":"complete"}"#));
    assert_path_eligibility(&f.candidate(&id));

    let sidecar = payload.join("commands/cmd/cleanup.json");
    std::fs::write(&sidecar, "{}").unwrap();
    assert_kept(
        f.source.remove_by_identity(&reviewed, &stale),
        RetainKind::Active,
        "awaits recovery",
    );
}

/// Terminals live in the daemon's memory, so a running daemon may hold one
/// on a session that has ended.
#[test]
fn a_running_daemon_keeps_every_payload() {
    let s = sandbox!("a_running_daemon_keeps_every_payload");
    let f = Fixture::new(&s);
    let (id, _, payload) = f.session();
    f.close(&id);
    let reviewed = f.candidate(&id);
    let stale = request(&f.inputs);
    let pid_file = f.paths.daemon().pid_file();
    std::fs::create_dir_all(pid_file.parent().unwrap()).unwrap();
    // This test process stands in for the daemon.
    std::fs::write(&pid_file, std::process::id().to_string()).unwrap();

    assert_retained(
        &f.candidate(&id),
        RetainKind::UnknownReference,
        "terminal attached",
    );
    assert_kept(
        f.source.remove_by_identity(&reviewed, &stale),
        RetainKind::UnknownReference,
        "terminal attached",
    );
    assert!(payload.exists() && pid_file.exists());
}

#[test]
fn a_clone_with_unpublished_work_is_kept() {
    let s = sandbox!("a_clone_with_unpublished_work_is_kept");
    let f = Fixture::new(&s);
    let (id, _, payload) = f.session();
    f.close(&id);
    let clone = RepoBuilder::at(&s, payload.join("app"))
        .file("a", "a")
        .init();
    assert_retained(&f.candidate(&id), RetainKind::UnpublishedWork, "no remote");
    clone.bare_remote("origin");
    assert_path_eligibility(&f.candidate(&id));
    clone.write("b", "b").commit("local");
    clone.git(&["update-ref", "refs/remotes/removed/main", "HEAD"]);
    let candidate = f.candidate(&id);
    assert_retained(&candidate, RetainKind::UnpublishedWork, "no remote has");
    assert!(matches!(f.remove(&candidate), RemovalOutcome::Retained(_)));
    assert!(clone.path().join("b").exists());
}

#[test]
fn a_clone_with_a_populated_submodule_is_kept() {
    let s = sandbox!("a_clone_with_a_populated_submodule_is_kept");
    let f = Fixture::new(&s);
    let (id, _, payload) = f.session();
    f.close(&id);
    let clone = RepoBuilder::at(&s, payload.join("app"))
        .file("a", "a")
        .init();
    let sub = RepoBuilder::at(&s, clone.path().join("sub"))
        .file("f", "f")
        .init();
    // Everything is committed and published, the submodule included.
    sub.git(&["remote", "add", "origin", "https://example.invalid/sub"]);
    sub.git(&["update-ref", "refs/remotes/origin/main", "HEAD"]);
    clone.commit("record sub");
    clone.bare_remote("origin");

    let candidate = f.candidate(&id);
    assert_retained(
        &candidate,
        RetainKind::UnpublishedWork,
        "sub: awman did not check inside",
    );
    assert!(matches!(f.remove(&candidate), RemovalOutcome::Retained(_)));
    assert!(sub.path().join("f").exists());
}

#[test]
fn a_missing_database_proves_nothing() {
    let s = sandbox!("a_missing_database_proves_nothing");
    let inputs = inputs(&s, None);
    let paths = ApiPaths::from_env(&inputs.env).unwrap();
    let id = WorkerSessionId::new().to_string();
    std::fs::create_dir_all(paths.session_dir(&id)).unwrap();
    let source = ApiSessionCleanup::with_inputs(inputs.clone()).unwrap();

    assert_retained(
        &candidate(&source, &inputs, &id),
        RetainKind::UnreadableMetadata,
        "no session database",
    );
    assert!(!paths.db_path().exists(), "discovery creates no database");
}

#[cfg(unix)]
#[test]
fn a_symlinked_payload_is_rejected() {
    let s = sandbox!("a_symlinked_payload_is_rejected");
    let f = Fixture::new(&s);
    let (id, _, payload) = f.session();
    f.close(&id);
    let reviewed = f.candidate(&id);
    let target = s.work().join("precious");
    std::fs::rename(&payload, &target).unwrap();
    std::os::unix::fs::symlink(&target, &payload).unwrap();

    let candidate = f.candidate(&id);
    assert!(!candidate.is_eligible(), "{candidate:#?}");
    for candidate in [&reviewed, &candidate] {
        assert!(!matches!(
            f.remove(candidate),
            RemovalOutcome::Deleted { .. }
        ));
    }
    assert!(target.join("commands/cmd/output.log").exists());
}

#[test]
fn missing_rows_and_changed_payloads_are_retained() {
    let s = sandbox!("missing_rows_and_changed_payloads_are_retained");
    let f = Fixture::new(&s);
    let missing = WorkerSessionId::new().to_string();
    let orphan = f.payload(&missing);
    assert_retained(
        &f.candidate(&missing),
        RetainKind::UnknownReference,
        "purge",
    );
    let (id, command, path) = f.session();
    f.close(&id);
    let reviewed = f.candidate(&id);
    assert_path_eligibility(&reviewed);
    std::fs::write(path.join("new"), "new work").unwrap();
    assert_kept(f.remove(&reviewed), RetainKind::Changed, "changed");
    f.db.update_command_started(&command, AT).unwrap();
    assert!(f
        .db
        .delete_closed_sessions_older_than(24)
        .unwrap()
        .is_empty());
    assert!(orphan.exists() && path.exists());
}

#[test]
fn incomplete_command_snapshots_and_unknown_checkouts_keep_the_payload() {
    use crate::data::workflow_state::{StepState, WorkflowState};
    let s = sandbox!("incomplete_command_snapshots_and_unknown_checkouts_keep_the_payload");
    let f = Fixture::new(&s);
    let (id, _, payload) = f.session();
    f.close(&id);
    let reviewed = f.candidate(&id);
    let mut state = WorkflowState::new("build".into(), &[], "hash".into(), None);
    state.set_status("compile", StepState::Cancelled);
    f.paths
        .write_command_workflow_state(&id, "cmd", &state)
        .unwrap();
    assert_retained(&f.candidate(&id), RetainKind::Active, "resumed");
    assert!(matches!(
        request(&f.inputs).roots.reference(
            RootKind::WorkflowRun,
            [state.invocation_id.to_string().as_str()]
        ),
        Reference::Referenced { .. }
    ));
    assert_kept(f.remove(&reviewed), RetainKind::Active, "resumed");
    state.set_status("compile", StepState::Succeeded);
    f.paths
        .write_command_workflow_state(&id, "cmd", &state)
        .unwrap();
    assert_path_eligibility(&f.candidate(&id));
    std::fs::create_dir(payload.join("repo")).unwrap();
    std::fs::write(payload.join("repo/local.txt"), "local").unwrap();
    assert_retained(
        &f.candidate(&id),
        RetainKind::UnpublishedWork,
        "Git history",
    );
    assert!(payload.exists());
}
