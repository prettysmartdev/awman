//! A restarted container gives the new daemon the PID of the killed one, and
//! the name in that PID is awman's too. All that the killed one left is there.
use super::*;
use awman::data::fs::daemon_process::Ownership;
use awman::engine::daemon::DaemonSupervisor;
use awman_test_support::Output;

fn daemon(w: &World, verb: &str) -> Output {
    let run = crate::support::awman(&w.s).args(["daemon", verb]);
    run.deadline(PATIENCE).run()
}

fn is_free(w: &World) -> bool {
    let supervisor = DaemonSupervisor::for_paths(w.paths().daemon());
    matches!(supervisor.ownership().unwrap(), Ownership::Free)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_killed_daemon_starts_again_with_the_same_pid() {
    let mut w = World::start(
        "daemon::kill_points::same_pid::a_killed_daemon_starts_again_with_the_same_pid",
        None,
    )
    .await;
    let paths = w.paths().daemon();
    let left = [
        paths.pid_file(),
        paths.server_meta_file(),
        paths.local_endpoint(),
    ];
    w.crash();
    assert!(left.iter().all(|path| path.exists()), "nothing is stale");
    assert!(is_free(&w));
    let status = daemon(&w, "status");
    status.assert_success();
    assert!(status.stdout_text().contains("not running"));
    let stop = daemon(&w, "stop");
    assert!(!stop.exit.success() && stop.stderr_text().contains("not running"));

    for _ in 0..2 {
        w.boot_on_its_own_pid().await;
        assert!(!is_free(&w));
        let second = daemon(&w, "start");
        assert!(!second.exit.success());
        let running = format!("already running (PID {})", w.pid());
        assert!(second.stderr_text().contains(&running));
        w.crash();
    }
    w.boot_on_its_own_pid().await;
    daemon(&w, "stop").assert_success();
    w.stopped();
    assert!(left.iter().all(|path| !path.exists()), "it cleans up");
    assert!(is_free(&w));
    w.boot().await;
    w.finish().await;
}

/// What a killed daemon had started lives on, and must not hold its lock.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_surviving_child_does_not_keep_the_lock() {
    let mut w = World::start(
        "daemon::kill_points::same_pid::a_surviving_child_does_not_keep_the_lock",
        None,
    )
    .await;
    w.agents_wait();
    let target = Target::local(&w, LeasedPrompt).await;
    let agent = target.last_agent(&w).await;
    w.crash();
    assert!(w.has_survivors(), "`docker run` was to outlive awman");
    assert!(is_free(&w));
    w.boot_on_its_own_pid().await;
    w.agents_finish();
    w.end(&agent);
    assert_ended(&w.settled(&target.command).await, target.kind.outcome());
    w.finish().await;
}
