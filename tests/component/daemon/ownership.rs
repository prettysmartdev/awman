//! Who owns a daemon's data folder, with real daemon processes: an OS file
//! lock that ends with its process decides it, whatever files are there.
//! `kill_points::same_pid` restarts one with the PID that it had.
use crate::support;
use awman::command::commands::daemon::{actions::Request, client::DaemonClient};
use awman::data::config::{env::EnvSnapshot, ConfigFile, FileKind};
use awman::data::fs::daemon_process::Ownership;
use awman::data::fs::private_files::{lock_private_exclusive, open_private_lock};
use awman::data::fs::{DaemonPaths, DataPaths};
use awman::engine::daemon::DaemonSupervisor;
use awman_test_support::{wait_for, wait_for_async, Exit, Output, OwnedChild, TestSandbox};
use serde_json::json;
use std::time::Duration;

const PATIENCE: Duration = Duration::from_secs(20);

struct Root {
    s: TestSandbox,
    env: EnvSnapshot,
    paths: DaemonPaths,
}

impl Root {
    fn new(id: &'static str) -> Self {
        let s = support::sandbox(id);
        let docker = s.install_fake(support::fake_cli_exe(), "docker");
        awman_test_support::fakes::docker_cli_baseline(&docker);
        let env = support::env_snapshot(&s);
        let config = json!({"runtime": {"kind": "docker"},
            "agents": {"auth": {"refresh": {"enabled": false}}},
            "daemon": {"features": {"engine": {"enabled": true},
                "squad": {"envPersistence": "none"}}}});
        let config = ConfigFile::from_value(config, FileKind::Global).unwrap();
        let path = awman::data::config::global_config_path(&env).unwrap();
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, serde_json::to_vec(&config.to_value()).unwrap()).unwrap();
        let data = DataPaths::from_env(&env).unwrap();
        data.ensure_root().unwrap();
        let paths = data.daemon();
        paths.ensure_root().unwrap();
        Self { s, env, paths }
    }

    fn start(&self) -> OwnedChild {
        let start = support::awman(&self.s).args(["daemon", "start"]);
        start.spawn()
    }

    fn run(&self, verb: &str) -> Output {
        let run = support::awman(&self.s).args(["daemon", verb]);
        run.deadline(PATIENCE).run()
    }

    fn ownership(&self) -> Ownership {
        let supervisor = DaemonSupervisor::for_paths(self.paths.clone());
        supervisor.ownership().unwrap()
    }

    /// Whether this process answers on the root's endpoint.
    async fn answers(&self, pid: u32) -> bool {
        let Ok(Some(client)) = DaemonClient::discover(&self.env) else {
            return false;
        };
        let status = client.call(&Request::get("/v1/status")).await;
        status.is_ok_and(|status| status["pid"].as_u64() == Some(u64::from(pid)))
    }

    async fn ready(&self, daemon: &OwnedChild) {
        wait_for_async("the daemon answers", PATIENCE, || async {
            self.answers(daemon.pid()).await.then_some(())
        })
        .await;
    }

    fn stop(&self, mut daemon: OwnedChild) {
        self.run("stop").assert_success();
        assert_eq!(daemon.wait(PATIENCE), Exit::Code(0));
        assert!(matches!(self.ownership(), Ownership::Free));
        assert!(!self.paths.pid_file().exists());
        assert!(!self.paths.server_meta_file().exists());
        #[cfg(unix)]
        assert!(!self.paths.local_endpoint().exists());
    }

    fn seed(&self, path: &std::path::Path, text: &str) {
        let _ = std::fs::remove_file(path);
        let mut file = awman::data::fs::private_files::create_private_file_new(path).unwrap();
        std::io::Write::write_all(&mut file, text.as_bytes()).unwrap();
    }
}

fn assert_refused(output: &Output, why: &str) {
    assert!(!output.exit.success(), "{}", output.stdout_text());
    let error = output.stderr_text();
    assert!(error.contains(why), "{error}");
}

/// Killed after it has claimed the root and before it has opened its database
/// or bound anything: the next start does not wait for any lock to grow old.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_daemon_killed_during_its_startup_starts_again_at_once() {
    let root =
        Root::new("daemon::ownership::a_daemon_killed_during_its_startup_starts_again_at_once");
    let data = DataPaths::from_env(&root.env).unwrap();
    let database = lock_private_exclusive(&data.migration_lock_path(), || Ok(())).unwrap();
    let mut daemon = root.start();
    let pid = daemon.pid();
    wait_for("the daemon owns its root", PATIENCE, || {
        if let Some(exit) = daemon.try_exit() {
            panic!("{exit:?}: {}", daemon.stderr_so_far());
        }
        matches!(root.ownership(), Ownership::Held(owner) if owner.pid == Some(pid)).then_some(())
    });
    assert!(!root.paths.server_meta_file().exists(), "still starting");
    assert_refused(&root.run("start"), &format!("already running (PID {pid})"));
    assert_refused(&root.run("stop"), "does not answer");
    assert!(daemon.try_exit().is_none());

    let killed = daemon.crash();
    #[cfg(unix)]
    assert_eq!(killed, Exit::Signal(9));
    #[cfg(not(unix))]
    assert!(!killed.success());
    assert!(root.paths.pid_file().exists(), "it could not clean up");
    assert!(matches!(root.ownership(), Ownership::Free));
    // What 0.16.0 leaves in the same place: fresh, and of a live process.
    let left = format!("{} {}", std::process::id(), uuid::Uuid::new_v4());
    root.seed(&root.paths.root().join("startup.lock"), &left);
    drop(database);

    let daemon = root.start();
    root.ready(&daemon).await;
    root.stop(daemon);
    root.s.finish();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_second_daemon_on_a_root_in_use_is_refused() {
    let root = Root::new("daemon::ownership::a_second_daemon_on_a_root_in_use_is_refused");
    // Two at once: one wins and the other one names it.
    let mut both = vec![root.start(), root.start()];
    let lost = wait_for("one of them is refused", PATIENCE, || {
        both.iter_mut().position(|child| child.try_exit().is_some())
    });
    let mut loser = both.remove(lost);
    let winner = both.remove(0);
    let running = format!("already running (PID {})", winner.pid());
    assert!(!loser.wait(PATIENCE).success());
    let error = loser.wait_for_stderr("already running", PATIENCE);
    assert!(error.contains(&running), "{error}");
    root.ready(&winner).await;

    let sidecar = std::fs::read(root.paths.server_meta_file()).unwrap();
    assert_refused(&root.run("start"), &running);
    // The PID is information. Without it, or with another daemon's, the root
    // is just as much in use, and nothing else is stopped for it.
    let other = Root::new("daemon::ownership::another_root_with_its_own_daemon");
    let bystander = other.start();
    other.ready(&bystander).await;
    std::fs::remove_file(root.paths.pid_file()).unwrap();
    assert_refused(&root.run("start"), "already running or starting");
    assert_refused(&root.run("stop"), "does not answer");
    root.seed(&root.paths.pid_file(), &bystander.pid().to_string());
    assert_refused(&root.run("start"), "already running");
    assert_refused(&root.run("stop"), "does not answer");
    assert!(other.answers(bystander.pid()).await);
    root.seed(&root.paths.pid_file(), &winner.pid().to_string());
    assert_eq!(
        std::fs::read(root.paths.server_meta_file()).unwrap(),
        sidecar
    );
    assert!(root.answers(winner.pid()).await);

    other.stop(bystander);
    root.stop(winner);
    for root in [other, root] {
        root.s.finish();
    }
}

/// A stale lock file is never removed: that would let two daemons own two
/// files of the same name.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_lock_files_outlive_every_daemon() {
    let root = Root::new("daemon::ownership::the_lock_files_outlive_every_daemon");
    let files = [
        root.paths.ownership_lock_file(),
        root.paths.publication_lock_file(),
    ];
    let first = root.start();
    root.ready(&first).await;
    // Opened now, locked through the same files afterwards.
    let open = files
        .clone()
        .map(|path| open_private_lock(&path, false).unwrap().unwrap());
    let old = DaemonClient::connect(&root.env).unwrap();
    root.stop(first);
    let second = root.start();
    root.ready(&second).await;
    assert!(open[0].try_lock().is_err(), "another file is locked now");
    let supervisor = DaemonSupervisor::for_paths(root.paths.clone());
    assert!(old.stop(&supervisor, Some(PATIENCE)).await.unwrap());
    assert!(
        root.answers(second.pid()).await,
        "a stale stop reached the successor"
    );
    root.stop(second);
    for (path, file) in files.iter().zip(&open) {
        assert_eq!(std::fs::metadata(path).unwrap().len(), 0);
        file.try_lock().unwrap();
        file.unlock().unwrap();
    }
    drop(open);
    root.s.finish();
}

/// hygiene-allow(H4): The endpoint is the product's own path for a root in the sandbox; the caller closes the listener before a daemon replaces its socket.
#[cfg(unix)]
fn serve_as_an_older_daemon(endpoint: &std::path::Path) -> std::os::unix::net::UnixListener {
    std::os::unix::net::UnixListener::bind(endpoint).unwrap()
}

/// A daemon of 0.16.0 holds no lock. While it serves, it is not replaced; the
/// same files without it stop nobody.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_older_daemon_that_still_serves_is_not_replaced() {
    use awman::data::fs::daemon_sidecar::{ServerSidecar, SidecarTransport, SidecarTransportKind};
    let root = Root::new("daemon::ownership::an_older_daemon_that_still_serves_is_not_replaced");
    let endpoint = root.paths.local_endpoint();
    let directory = endpoint.parent().unwrap();
    awman::data::fs::private_files::create_private_dir(directory).unwrap();
    let transport = SidecarTransport {
        kind: SidecarTransportKind::UnixSocket,
        address: endpoint.display().to_string(),
    };
    let pid = std::process::id();
    let sidecar = ServerSidecar::current(pid, transport);
    sidecar.write(&root.paths.server_meta_file()).unwrap();
    root.seed(&root.paths.pid_file(), &pid.to_string());
    let older = serve_as_an_older_daemon(&endpoint);
    assert_refused(&root.run("start"), &format!("already running (PID {pid})"));
    std::fs::remove_file(root.paths.pid_file()).unwrap();
    assert_refused(&root.run("start"), "already running or starting");
    let kept = ServerSidecar::read(&root.paths.server_meta_file()).unwrap();
    assert_eq!(kept, Some(sidecar));

    root.seed(&root.paths.pid_file(), &pid.to_string());
    drop(older);
    assert!(endpoint.exists(), "its socket stays behind");
    let daemon = root.start();
    root.ready(&daemon).await;
    root.stop(daemon);
    root.s.finish();
}
