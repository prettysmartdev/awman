//! awman is killed after the agent of a command has ended, and before the
//! work of the command was pushed. No such command is `done` unless its work
//! is at the remote, or there was none.
//!
//! CONSTRUCTED: the end of the execution is recorded with awman's own code
//! while no daemon runs. Nothing can be held between it and the push.
use super::*;
use crate::support::no_secrets::assert_absent;
use awman::command::automation::{controller, results::HeadlessObservation};
use awman::command::commands::api_server::owned_runtime::command_container_prefix;
use awman::data::api_lifecycle_store::{CommandLifecycleStore, RunRecord};
use awman::data::daemon_state::{CommandListener, CommandRequestContext};
use awman::data::fs::{api_db::CommandTerms, api_labels::Labels};
use awman::data::ids::{CommandId, ExecutionId};
use awman::data::push_recovery::{PushBaseline, SavedPushBaseline};
use awman::data::settings_profile::NativeSessionId;
use std::path::{Path, PathBuf};
use std::sync::Arc;

const ANSWER: &str = "the confirmed answer";
const PUSH_FAILED: (&str, Option<&str>) = ("error", Some("push_failed"));

/// Run Git and return what it prints, without the last line end.
fn git(w: &World, dir: &Path, args: &[&str]) -> String {
    let identity = ["-c", "user.name=t", "-c", "user.email=t@example.invalid"];
    let command = w.s.command("git").args(identity).args(args);
    let run = command.current_dir(dir).run();
    run.assert_success();
    run.stdout_text().trim_end().to_owned()
}

fn remote(w: &World) -> PathBuf {
    w.s.root().join("remotes/origin.git")
}

/// Where the branch points at the remote.
fn at_remote(w: &World, branch: &str) -> Option<String> {
    let name = format!("refs/heads/{branch}");
    let line = git(w, &remote(w), &["for-each-ref", &name]);
    line.split_whitespace().next().map(str::to_owned)
}

/// A commit of the command's work.
fn commit(w: &World, clone: &Path, file: &str) -> String {
    std::fs::write(clone.join(file), file).unwrap();
    git(w, clone, &["add", file]);
    git(w, clone, &["commit", "-q", "-m", file]);
    git(w, clone, &["rev-parse", "HEAD"])
}

fn clone_of(w: &World, session: &str) -> PathBuf {
    let record = w.store().get_session(session).unwrap().unwrap();
    record.cloned_path.unwrap().into()
}

/// A command whose worker is dead, on its first attempt.
fn claimed(w: &World, session: &str, subcommand: &str) -> CommandId {
    claimed_under(w, session, subcommand, None)
}

/// The same for a command that runs under the owner lease of this epoch.
fn claimed_under(w: &World, session: &str, subcommand: &str, epoch: Option<u64>) -> CommandId {
    let (store, id) = (w.store(), CommandId::new());
    let log = w.paths().command_log_path(session, id.as_str());
    std::fs::create_dir_all(log.parent().unwrap()).unwrap();
    let args = json!(["--automation", "headless", "--agent", "claude", "say hello"]);
    store
        .enqueue_command_with_terms(
            id.as_str(),
            session,
            subcommand,
            &args.to_string(),
            log.to_str().unwrap(),
            &Labels::empty(),
            &CommandRequestContext {
                profile_owner: false,
                direct: false,
                listener_name: None,
                listener: CommandListener::Local,
                trace_parent: None,
            },
            CommandTerms {
                lease_epoch: epoch,
                ..Default::default()
            },
        )
        .unwrap();
    let claimed = store.claim_next_command("worker-dead").unwrap().unwrap();
    assert_eq!(claimed.id, id.as_str());
    id
}

/// The branch as it is now, as the worker records it before a command. The
/// files that the setup of the session wrote are removed: they would be
/// pushed too.
fn save_baseline(w: &World, session: &str, command: &CommandId, unpublished: bool) {
    git(w, &clone_of(w, session), &["clean", "-fdq"]);
    let baseline = PushBaseline {
        head: git(w, &clone_of(w, session), &["rev-parse", "HEAD"]),
        origin_sha: at_remote(w, "work"),
        unpublished,
    };
    let saved = SavedPushBaseline::Ready(baseline);
    assert!(w.store().save_push_baseline(command, 1, &saved).unwrap());
}

/// The agent of the command has ended, and that is recorded.
fn agent_ended(w: &World, command: &CommandId, outcome: Result<(), &str>) {
    let run = super::super::restart_recovery::automation_run(
        Arc::new(w.store()),
        command,
        &ExecutionId::new(),
    );
    let observed = HeadlessObservation {
        identity: Some(NativeSessionId::parse("session-1").unwrap()),
        outcome: Some(match outcome {
            Ok(()) => Ok(Some(ANSWER.into())),
            Err(error) => Err(error.into()),
        }),
        protocol_error: None,
    };
    run.finish_observed(&observed, Ok(0), false);
    controller::global().release_leases(command);
}

/// A successful prompt that made `work` of the clone, and nothing after that.
/// Returns the command and what `work` returned.
fn ended<T>(w: &World, session: &str, work: impl FnOnce(&Path) -> T) -> (CommandId, T) {
    let command = claimed(w, session, "exec prompt");
    save_baseline(w, session, &command, false);
    let made = work(&clone_of(w, session));
    agent_ended(w, &command, Ok(()));
    (command, made)
}

fn pushed_field(value: &Value) -> Option<&Value> {
    value["result"].as_object().unwrap().get("pushed")
}

/// The command never ran again, and its end was told once, with its answer.
fn assert_told_once(w: &World, session: &str, value: &Value) {
    let command = value["id"].as_str().unwrap();
    assert_eq!(value["attempt"], 1, "{value}");
    assert_eq!(value["result"]["final_message"], ANSWER, "{value}");
    assert_eq!(value["result"]["automation"]["completion_verified"], true);
    assert!(w.launches(command).is_empty());
    let events = w.paths().read_command_events(session, command);
    let events: Vec<Value> = events
        .iter()
        .map(|event| serde_json::to_value(event).unwrap())
        .collect();
    let told: Vec<_> = events
        .iter()
        .map(|event| &event["payload"])
        .filter(|payload| payload["type"] == "CommandStatus")
        .map(|payload| &payload["data"])
        .collect();
    assert_eq!(told.len(), 1, "{events:#?}");
    assert_eq!(pushed_field(told[0]), pushed_field(value));
    assert_eq!(w.terminal_events(session, command), 1);
}

fn pushed_ref(sha: &str) -> Value {
    json!({"remote": "origin", "branch": "work", "sha": sha})
}

/// Killed before the push, awman pushes the commits and the files that the
/// agent left, before it says `done`. Until then it keeps the clone, although
/// the session closes with its command.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn restart_publishes_ended_prompt_before_done() {
    let id = "daemon::kill_points::pushes::restart_publishes_ended_prompt_before_done";
    let mut w = World::start(id, None).await;
    let session = w.session(None, w.pushed()).await;
    w.crash();
    let clone = clone_of(&w, &session);
    let (command, made) = ended(&w, &session, |clone| {
        let made = commit(&w, clone, "committed");
        std::fs::write(clone.join("left"), "left").unwrap();
        made
    });
    CommandLifecycleStore::open(Arc::new(w.store()))
        .unwrap()
        .record_run(&RunRecord {
            session_id: session.parse().unwrap(),
            command_id: command.clone(),
            close_on_finish: true,
            created_at: "2026-01-01T00:00:00Z".into(),
        })
        .unwrap();
    w.hold_pushes();
    w.boot().await;
    w.wait_for_push();
    let value = w.view(command.as_str()).await;
    assert_eq!(value["status"], "running", "{value}");
    assert_eq!(at_remote(&w, "work"), None);
    assert!(clone.join("left").exists());
    w.release_pushes();

    let value = w.settled(command.as_str()).await;
    assert_ended(&value, DONE);
    let sha = at_remote(&w, "work").expect("the branch is pushed");
    assert_eq!(pushed_field(&value), Some(&pushed_ref(&sha)));
    let origin = remote(&w);
    assert_eq!(git(&w, &origin, &["rev-parse", "work~1"]), made);
    assert_eq!(git(&w, &origin, &["show", "work:left"]), "left");
    assert_told_once(&w, &session, &value);
    awman_test_support::wait_for("the clone is deleted", PATIENCE, || {
        (!clone.exists()).then_some(())
    });
    w.crash_and_boot().await;
    assert_eq!(w.remote_calls().0, 1);
    w.finish().await;
}

/// What can't be pushed fails the command, and nothing is forced.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn restart_refused_or_missing_clone_fails_push() {
    let id = "daemon::kill_points::pushes::restart_refused_or_missing_clone_fails_push";
    let mut w = World::start(id, None).await;
    let mut sessions = Vec::new();
    for _ in 0..3 {
        sessions.push(w.session(None, w.pushed()).await);
    }
    w.crash();
    let [refused, missing, unknown] = &sessions[..] else {
        unreachable!()
    };
    let (first, work) = ended(&w, refused, |clone| commit(&w, clone, "work"));
    let (second, ()) = ended(&w, missing, |clone| {
        commit(&w, clone, "work");
        std::fs::remove_dir_all(clone).unwrap();
    });
    // As an older awman leaves it, which did not record the branch.
    let third = claimed(&w, unknown, "exec prompt");
    commit(&w, &clone_of(&w, unknown), "work");
    agent_ended(&w, &third, Ok(()));
    // Somebody else pushed to the branch meanwhile.
    let other = commit(&w, &w.seed, "other");
    let origin = remote(&w).display().to_string();
    git(
        &w,
        &w.seed,
        &["push", "-q", &origin, "HEAD:refs/heads/work"],
    );
    w.boot().await;
    for (session, command) in [(refused, &first), (missing, &second), (unknown, &third)] {
        let value = w.settled(command.as_str()).await;
        assert_ended(&value, PUSH_FAILED);
        assert_eq!(value["result"]["failure"]["stage"], "push", "{value}");
        assert_eq!(value["exit_code"], 1);
        assert_eq!(pushed_field(&value), Some(&Value::Null));
        assert_told_once(&w, session, &value);
    }
    assert_eq!(at_remote(&w, "work"), Some(other));
    assert_eq!(w.remote_calls().0, 0);
    w.crash();
    let clone = clone_of(&w, refused);
    assert_eq!(git(&w, &clone, &["rev-parse", "HEAD"]), work);
    w.boot().await;
    w.finish().await;
}

/// Without any work the command is `done`, and says that nothing was pushed.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn restart_nothing_to_push_is_explicit_null() {
    let id = "daemon::kill_points::pushes::restart_nothing_to_push_is_explicit_null";
    let mut w = World::start(id, None).await;
    for published in [false, true] {
        if published {
            let origin = remote(&w);
            git(&w, &origin, &["branch", "work", "HEAD"]);
        }
        let before = at_remote(&w, "work");
        let session = w.session(None, w.pushed()).await;
        w.crash();
        let (command, ()) = ended(&w, &session, |_| ());
        w.boot().await;
        let value = w.settled(command.as_str()).await;
        assert_ended(&value, DONE);
        assert_eq!(value["exit_code"], 0);
        assert_eq!(pushed_field(&value), Some(&Value::Null));
        assert_told_once(&w, &session, &value);
        assert_eq!(at_remote(&w, "work"), before);
    }
    assert_eq!(w.remote_calls().0, 0);
    w.finish().await;
}

/// A setup commit is due even though the agent left HEAD unchanged.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn restart_publishes_an_unchanged_unpublished_head() {
    let id = "daemon::kill_points::pushes::restart_publishes_an_unchanged_unpublished_head";
    let mut w = World::start(id, None).await;
    let session = w.session(None, w.pushed()).await;
    w.crash();
    let made = commit(&w, &clone_of(&w, &session), "setup");
    let command = claimed(&w, &session, "exec prompt");
    save_baseline(&w, &session, &command, true);
    agent_ended(&w, &command, Ok(()));
    w.boot().await;
    let value = w.settled(command.as_str()).await;
    assert_ended(&value, DONE);
    assert_eq!(pushed_field(&value), Some(&pushed_ref(&made)));
    assert_eq!(at_remote(&w, "work"), Some(made));
    assert_eq!(w.remote_calls().0, 1);
    w.finish().await;
}

/// A crash after setting aside a damaged completion cannot authorize Git.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_second_restart_remembers_an_unreadable_completion() {
    let id = "daemon::kill_points::pushes::a_second_restart_remembers_an_unreadable_completion";
    let mut w = World::start(id, None).await;
    let session = w.session(None, w.pushed()).await;
    w.crash();
    let (command, _) = ended(&w, &session, |clone| commit(&w, clone, "private"));
    let paths = w.paths();
    let file = paths.command_completion_path(&session, command.as_str());
    std::fs::write(file, "{").unwrap();
    paths
        .set_command_completion_aside(&session, command.as_str())
        .unwrap();
    w.boot().await;
    let value = w.settled(command.as_str()).await;
    assert_ended(&value, ("error", Some("execution_lost")));
    assert_eq!(pushed_field(&value), Some(&Value::Null));
    assert_eq!(w.remote_calls().0, 0);
    assert_eq!(at_remote(&w, "work"), None);
    w.finish().await;
}

/// Work that had reached the remote before the kill is recorded as pushed,
/// whether the clone knows it or not, and is not pushed again. So is a merge
/// that was in the clone before the command.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn restart_records_already_landed_push_once() {
    let id = "daemon::kill_points::pushes::restart_records_already_landed_push_once";
    let mut w = World::start(id, None).await;
    for (known_to_clone, by_setup) in [(false, false), (true, false), (true, true)] {
        let session = w.session(None, w.pushed()).await;
        w.crash();
        let origin = remote(&w).display().to_string();
        let clone = clone_of(&w, &session);
        let name = format!("work-{known_to_clone}-{by_setup}");
        let made = by_setup.then(|| commit(&w, &clone, &name));
        let command = claimed(&w, &session, "exec prompt");
        save_baseline(&w, &session, &command, by_setup);
        let made = made.unwrap_or_else(|| commit(&w, &clone, &name));
        git(&w, &clone, &["push", "-q", &origin, "HEAD:refs/heads/work"]);
        if known_to_clone {
            let tracking = "refs/remotes/origin/work";
            git(&w, &clone, &["update-ref", tracking, "HEAD"]);
        }
        agent_ended(&w, &command, Ok(()));
        w.boot().await;
        let value = w.settled(command.as_str()).await;
        assert_ended(&value, DONE);
        assert_eq!(pushed_field(&value), Some(&pushed_ref(&made)));
        assert_told_once(&w, &session, &value);
        assert_eq!(at_remote(&w, "work"), Some(made));
    }
    assert_eq!(w.remote_calls().0, 0);
    w.finish().await;
}

/// The push had landed, and somebody has added a commit on top of it since.
/// The work is on the branch, and the newer commit stays.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn restart_records_a_landed_push_that_others_built_on() {
    let id = "daemon::kill_points::pushes::restart_records_a_landed_push_that_others_built_on";
    let mut w = World::start(id, None).await;
    let session = w.session(None, w.pushed()).await;
    w.crash();
    let origin = remote(&w).display().to_string();
    let to_branch = ["push", "-q", &origin, "HEAD:refs/heads/work"];
    let (command, made) = ended(&w, &session, |clone| {
        let made = commit(&w, clone, "work");
        git(&w, clone, &to_branch);
        made
    });
    git(&w, &w.seed, &["fetch", "-q", &origin, "work"]);
    git(&w, &w.seed, &["checkout", "-q", "FETCH_HEAD"]);
    let newer = commit(&w, &w.seed, "newer");
    git(&w, &w.seed, &to_branch);
    w.boot().await;
    let value = w.settled(command.as_str()).await;
    assert_ended(&value, DONE);
    assert_eq!(pushed_field(&value), Some(&pushed_ref(&made)));
    assert_told_once(&w, &session, &value);
    assert_eq!(at_remote(&w, "work"), Some(newer));
    assert_eq!(w.remote_calls().0, 0);
    w.finish().await;
}

/// The push of the killed awman still runs and lands while the next awman
/// pushes the same commit, which the remote then refuses.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_push_that_lands_during_the_recovered_one_is_recorded() {
    let id = "daemon::kill_points::pushes::a_push_that_lands_during_the_recovered_one_is_recorded";
    let mut w = World::start(id, None).await;
    let session = w.session(None, w.pushed()).await;
    w.crash();
    let (command, made) = ended(&w, &session, |clone| commit(&w, clone, "work"));
    let first = w.let_the_first_push_land_during_the_second();
    w.boot().await;
    awman_test_support::wait_for("the first push has arrived", PATIENCE, || {
        first.exists().then_some(())
    });
    w.crash_and_boot().await;
    let value = w.settled(command.as_str()).await;
    assert_ended(&value, DONE);
    assert_eq!(pushed_field(&value), Some(&pushed_ref(&made)));
    assert_told_once(&w, &session, &value);
    assert_eq!(at_remote(&w, "work"), Some(made));
    assert_eq!(w.remote_calls().0, 2);
    w.finish().await;
}

/// While a container of the command may still write to the clone, nothing is
/// pushed. Then the push goes out under the lease, which has lived on.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_leased_push_waits_until_the_containers_are_gone() {
    let id = "daemon::kill_points::pushes::a_leased_push_waits_until_the_containers_are_gone";
    let mut w = World::start(id, None).await;
    let session = w.session(Some(1), w.pushed()).await;
    w.crash();
    let clone = clone_of(&w, &session);
    let command = claimed_under(&w, &session, "exec prompt", Some(1));
    save_baseline(&w, &session, &command, false);
    agent_ended(&w, &command, Ok(()));
    let container = format!("{}left", command_container_prefix(command.as_str()));
    w.keep(&container);
    w.boot().await;
    w.removed(&container, 1).await;
    assert_eq!(w.view(command.as_str()).await["status"], "running");
    assert_eq!(w.remote_calls().0, 0);
    // What it wrote until its end is pushed too.
    let made = commit(&w, &clone, "late");
    w.unlist(&container);
    let value = w.settled(command.as_str()).await;
    assert_ended(&value, DONE);
    assert_eq!(pushed_field(&value), Some(&pushed_ref(&made)));
    assert_eq!(at_remote(&w, "work"), Some(made));
    w.finish().await;
}

/// Killed again while it recovers: once when the remote has the push and
/// awman does not know it, once when only its file has the end.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn second_crash_during_recovered_push_is_idempotent() {
    let id = "daemon::kill_points::pushes::second_crash_during_recovered_push_is_idempotent";
    let mut w = World::start(id, None).await;
    let session = w.session(None, w.pushed()).await;
    w.crash();
    let (command, _) = ended(&w, &session, |clone| {
        std::fs::write(clone.join("left"), "left").unwrap()
    });
    w.hold_landed_pushes();
    w.boot().await;
    w.wait_for_push();
    let landed = at_remote(&w, "work").expect("the remote has it");
    w.crash();
    w.release_pushes();
    awman_test_support::wait_for("the first push has ended", PATIENCE, || {
        (!w.has_survivors() && w.remote_calls().0 == 1).then_some(())
    });

    w.refuse_final_rows(true);
    w.boot().await;
    let file = w
        .paths()
        .command_completion_path(&session, command.as_str());
    awman_test_support::wait_for("its end is recorded", PATIENCE, || {
        file.exists().then_some(())
    });
    assert_eq!(w.view(command.as_str()).await["status"], "running");
    w.crash();
    w.refuse_final_rows(false);
    let asked = w.remote_calls();

    w.boot().await;
    let value = w.settled(command.as_str()).await;
    assert_ended(&value, DONE);
    assert_eq!(pushed_field(&value), Some(&pushed_ref(&landed)));
    assert_told_once(&w, &session, &value);
    assert_eq!(w.remote_calls(), asked, "a recorded end needs no Git");
    assert_eq!(at_remote(&w, "work"), Some(landed));
    assert!(!file.exists());
    w.crash_and_boot().await;
    assert_eq!(w.settled(command.as_str()).await, value);
    assert_eq!(w.terminal_events(&session, command.as_str()), 1);
    // The session is free again.
    let next = w.submit_when_free(&prompt(&session, None)).await;
    assert_ended(&w.settled(&next).await, DONE);
    w.finish().await;
}

/// A cancel stops the push that a restart finishes, and ends the command.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_cancel_stops_a_recovered_push() {
    let id = "daemon::kill_points::pushes::a_cancel_stops_a_recovered_push";
    let mut w = World::start(id, None).await;
    let session = w.session(None, w.pushed()).await;
    w.crash();
    let (command, _) = ended(&w, &session, |clone| commit(&w, clone, "work"));
    w.hold_pushes();
    w.boot().await;
    w.wait_for_push();
    let cancel = format!("{COMMANDS}/{command}/cancel");
    assert_eq!(w.ask("POST", &cancel, None).await.0, 202);
    // The remote still holds the push.
    let value = w.settled(command.as_str()).await;
    assert_eq!(value["status"], "cancelled", "{value}");
    assert_eq!(pushed_field(&value), Some(&Value::Null));
    assert_told_once(&w, &session, &value);
    w.release_pushes();
    w.finish().await;
}

/// The credential of the caller is lost with the daemon. Nothing is asked of
/// the remote with another one.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn restart_lost_git_auth_never_uses_ambient() {
    const TOKEN: &str = "test-secret-recovered-push-token";
    let id = "daemon::kill_points::pushes::restart_lost_git_auth_never_uses_ambient";
    let mut w = World::start(id, Some(TOKEN)).await;
    w.s.redact(TOKEN);
    let mut extra = w.pushed();
    extra["git_auth"] = json!({"kind": "basic", "username": "alice", "password": TOKEN});
    let changed = w.session(None, extra.clone()).await;
    let clean = w.session(None, extra).await;
    w.crash();
    let (first, _) = ended(&w, &changed, |clone| commit(&w, clone, "work"));
    let (second, ()) = ended(&w, &clean, |_| ());
    let asked = w.remote_calls();
    w.boot().await;
    for (session, command) in [(&changed, &first), (&clean, &second)] {
        let value = w.settled(command.as_str()).await;
        assert_ended(&value, ("error", Some("credentials_lost")));
        assert_eq!(value["result"]["failure"]["stage"], "git_auth", "{value}");
        assert_eq!(pushed_field(&value), Some(&Value::Null));
        assert_told_once(&w, session, &value);
    }
    assert_eq!(w.remote_calls(), asked);
    assert_absent(&w.s.awman_home(), &[TOKEN]);
    w.finish().await;
}

/// Only a success of a prompt whose session pushes is pushed.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn restart_skips_failed_cancelled_paused_and_nonpush() {
    let id = "daemon::kill_points::pushes::restart_skips_failed_cancelled_paused_and_nonpush";
    let mut w = World::start(id, None).await;
    let mut sessions = Vec::new();
    for push in [true, true, true, true, true, false] {
        let mut extra = w.pushed();
        extra["push"] = json!(push);
        sessions.push(w.session(None, extra).await);
    }
    w.crash();
    let start = |n: usize, subcommand: &str| {
        let command = claimed(&w, &sessions[n], subcommand);
        save_baseline(&w, &sessions[n], &command, false);
        commit(&w, &clone_of(&w, &sessions[n]), "work");
        command
    };
    let failed = start(0, "exec prompt");
    agent_ended(&w, &failed, Err("the agent failed"));
    let cancelled = start(1, "exec prompt");
    agent_ended(&w, &cancelled, Ok(()));
    CommandLifecycleStore::open(Arc::new(w.store()))
        .unwrap()
        .request_cancel(&cancelled, "2026-01-01T00:00:00Z")
        .unwrap();
    // The exit code that an interactive agent was seen to end with.
    let bad_exit = start(2, "exec prompt");
    agent_ended(&w, &bad_exit, Ok(()));
    w.store()
        .with_conn(|conn| {
            let sql =
                "UPDATE commands SET result = json_set(result, '$.exit_code', 3) WHERE id = ?1";
            Ok(conn.execute(sql, [bad_exit.as_str()])?)
        })
        .unwrap();
    // Its agent did not end.
    let lost = start(3, "exec prompt");
    let chat = start(4, "chat");
    agent_ended(&w, &chat, Ok(()));
    let unpushed = start(5, "exec prompt");
    agent_ended(&w, &unpushed, Ok(()));
    w.boot().await;

    let null = Some(&Value::Null);
    let failure = |value: &Value| value["result"]["failure"]["code"].clone();
    let value = w.settled(failed.as_str()).await;
    assert_eq!(
        (&value["status"], pushed_field(&value)),
        (&json!("error"), null)
    );
    assert_eq!(value["result"]["failure"]["stage"], "step", "{value}");
    let value = w.settled(cancelled.as_str()).await;
    assert_eq!(value["status"], "cancelled", "{value}");
    assert_eq!(pushed_field(&value), null);
    let value = w.settled(bad_exit.as_str()).await;
    assert_eq!(failure(&value), "step_failed", "{value}");
    assert_eq!(
        (&value["exit_code"], pushed_field(&value)),
        (&json!(3), null)
    );
    let value = w.settled(lost.as_str()).await;
    assert_eq!(failure(&value), "execution_lost", "{value}");
    assert_eq!(pushed_field(&value), null);
    let value = w.settled(chat.as_str()).await;
    assert_ended(&value, DONE);
    assert_eq!(pushed_field(&value), null);
    let value = w.settled(unpushed.as_str()).await;
    assert_ended(&value, DONE);
    assert_eq!(pushed_field(&value), None);
    assert_eq!(at_remote(&w, "work"), None);
    assert_eq!(w.remote_calls().0, 0);
    w.finish().await;
}

/// The worker records the branch before the agent of a command starts.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_branch_is_recorded_before_the_agent_runs() {
    let id = "daemon::kill_points::pushes::the_branch_is_recorded_before_the_agent_runs";
    let mut w = World::start(id, None).await;
    w.agents_wait();
    let session = w.session(None, w.pushed()).await;
    let command = w.submit(&prompt(&session, None)).await;
    w.agent(&command, 1).await;
    w.crash();
    let clone = clone_of(&w, &session);
    let head = git(&w, &clone, &["rev-parse", "HEAD"]);
    let saved = w.store().push_baseline(&command.parse().unwrap(), 1);
    let expected = PushBaseline {
        head,
        origin_sha: None,
        unpublished: false,
    };
    assert_eq!(saved.unwrap(), Some(SavedPushBaseline::Ready(expected)));
    w.docker.release();
    w.agents_finish();
    w.boot().await;
    let value = w.settled(&command).await;
    assert_ended(&value, ("error", Some("execution_lost")));
    assert_eq!(pushed_field(&value), Some(&Value::Null));
    w.finish().await;
}
