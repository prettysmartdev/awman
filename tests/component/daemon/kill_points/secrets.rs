//! No secret value is on disk after a kill: every file below awman's data
//! folder is read, the database, its journal, the logs, the events, the
//! idempotency records and the published histories among them.
use super::*;
use crate::support::no_secrets::{assert_absent, files_with};
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;

const TOKEN: &str = "test-secret-kill-points-git-token";
const VALUE: &str = "test-secret-kill-points-command-value";
const LOST: &str = "5f0c4e52-7a51-4b8e-9d3a-0c6c1c6f1b11";

fn data(w: &World) -> PathBuf {
    w.paths().data_paths().root().to_path_buf()
}

fn with_secret(session: &str) -> Value {
    let mut body = prompt(session, None);
    body["args"] = json!([
        "--agent",
        "claude",
        "--overlay",
        "env(CRASH_VALUE)",
        "say hello"
    ]);
    body["secrets"] = json!({"CRASH_VALUE": VALUE});
    body
}

/// The daemon knows the Git token of the session and the secrets of two
/// commands: one whose agent prints them, and one that waits.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn no_secret_is_left_by_a_killed_daemon() {
    let id = "daemon::kill_points::secrets::no_secret_is_left_by_a_killed_daemon";
    for in_push in [false, true] {
        let mut w = World::start(id, Some(TOKEN)).await;
        w.s.redact(TOKEN);
        w.s.redact(VALUE);
        let mut remote = w.pushed();
        remote["git_auth"] = json!({"kind": "basic", "username": "alice", "password": TOKEN});
        let session = w.session(None, remote).await;
        // More than awman buffers before it writes to its log.
        let printed = format!("the agent says {VALUE} and {TOKEN}\n").repeat(500);
        let run = w.docker.on(&["run", "--rm"]).read_stdin().stdout(&printed);
        if in_push {
            // Installs the rule.
            drop(run);
            w.hold_pushes();
        } else {
            run.hold_after_output();
        }
        let running = w.submit_with_key("key-1", &with_secret(&session)).await;
        let waiting = w.submit_with_key("key-2", &with_secret(&session)).await;
        if in_push {
            w.wait_for_push();
            let log = w.view(&running).await["log_path"].clone();
            awman_test_support::wait_for("the agent's output is logged", PATIENCE, || {
                let log = std::fs::read_to_string(log.as_str().unwrap()).unwrap();
                log.contains("the agent says").then_some(())
            });
        } else {
            w.agent(&running, 1).await;
        }
        let launch = w.launches(&running).remove(0).1;
        assert_eq!(
            launch.env.get("CRASH_VALUE").map(String::as_str),
            Some(VALUE)
        );
        assert_absent(&data(&w), &[TOKEN, VALUE]);
        w.crash();
        assert_absent(&data(&w), &[TOKEN, VALUE]);
        if in_push {
            w.release_pushes();
        } else {
            w.docker.release();
        }
        w.boot().await;
        assert_ended(
            &w.settled(&running).await,
            ("error", Some("execution_lost")),
        );
        // Its secrets were nowhere, so it can't run any more.
        let lost = w.settled(&waiting).await;
        assert_eq!(lost["status"], "error", "{lost}");
        let code = lost["result"]["failure"]["code"].as_str();
        assert!(
            ["secrets_lost", "credentials_lost"].contains(&code.unwrap()),
            "{lost}"
        );
        assert!(w.launches(&waiting).is_empty());
        assert_eq!(w.launches(&running).len(), 1);
        assert_absent(&data(&w), &[TOKEN, VALUE]);
        w.finish().await;
    }
}

/// A run with a settings profile keeps its history in a private copy. When it
/// is lost, that copy waits for the secrets with which it can be checked. It
/// is the one place that may hold them.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn only_the_private_copy_of_a_lost_run_can_hold_a_secret() {
    let id = "daemon::kill_points::secrets::only_the_private_copy_of_a_lost_run_can_hold_a_secret";
    let mut w = World::start(id, None).await;
    w.s.redact(VALUE);
    w.docker.on(&["inspect"]).stderr("no such object\n").exit(1);
    let init = json!({"type": "system", "subtype": "init", "session_id": LOST});
    let run = w.docker.on(&["run", "--rm"]).read_stdin();
    run.stdout(&format!("{init}\n")).hold_after_output();
    let session = w.session(None, json!({})).await;
    let mut body = with_secret(&session);
    let args = body["args"].as_array_mut().unwrap();
    args.splice(0..0, [json!("--settings-profile"), json!("review")]);
    let command = w.submit(&body).await;
    // Its record names the conversation while the agent still runs.
    let root = data(&w);
    let copy = awman_test_support::wait_for("the private copy", PATIENCE, || {
        let record = files_with(&root, &[LOST]);
        let record = record.iter().find(|file| file.ends_with("manifest.json"))?;
        let runs = std::fs::read_dir(record.parent()?.join("runs")).ok()?;
        runs.map(|run| run.unwrap().path()).next()
    });
    assert_absent(&root, &[VALUE]);
    let history = copy.join(".claude/projects/work");
    std::fs::create_dir_all(&history).unwrap();
    let line = json!({"sessionId": LOST, "text": VALUE});
    std::fs::write(history.join(format!("{LOST}.jsonl")), format!("{line}\n")).unwrap();
    w.crash();
    w.docker.release();
    for _ in 0..2 {
        w.boot().await;
        assert_ended(
            &w.settled(&command).await,
            ("error", Some("execution_lost")),
        );
        let holding = files_with(&root, &[VALUE]);
        assert!(!holding.is_empty(), "the history was dropped");
        assert!(
            holding.iter().all(|file| file.starts_with(&copy)),
            "{holding:?}"
        );
        let mode = std::fs::metadata(&copy).unwrap().permissions().mode();
        assert_eq!(mode & 0o077, 0, "others can read it");
        w.crash();
    }
    w.boot().await;
    w.finish().await;
}
