//! The binary's logger and daemon with a stderr that cannot be written, as
//! when the disk holding the daemon log is full.

#[path = "../../../src/logging.rs"]
mod production_logging;

use crate::support::{
    self,
    backend::{Backend, BackendKind},
};
use awman::command::commands::daemon::{actions::Request, client::DaemonClient};
use awman_test_support::{Exit, OwnedCommand, Ready, TestSandbox};
use std::io::Write;
use std::path::Path;
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc,
};
use std::time::Duration;

/// Extra test filter, matching no test, that tells the re-executed test
/// process to run the logger itself.
const CHILD: &str = "run-the-logger-child";

/// Ways to make every write to stderr fail. A read-only descriptor is not
/// one: Rust's stderr treats EBADF as success.
#[derive(Clone, Copy, Debug)]
enum BrokenStderr {
    /// ENOSPC, the failure of a full disk.
    #[cfg(target_os = "linux")]
    DevFull,
    /// EPIPE from a FIFO without a reader: works on every Unix.
    NoReader,
}

impl BrokenStderr {
    const ALL: &[Self] = &[
        #[cfg(target_os = "linux")]
        Self::DevFull,
        Self::NoReader,
    ];

    /// `program args…` with this stderr. The shell execs it, so the child is
    /// the program itself.
    fn command(self, sandbox: &TestSandbox, program: &Path, args: &[&str]) -> OwnedCommand {
        let fifo = sandbox.tmp().join("stderr-without-reader");
        let redirect = match self {
            #[cfg(target_os = "linux")]
            Self::DevFull => "shift; exec \"$@\" 2>/dev/full",
            Self::NoReader => {
                if !fifo.exists() {
                    let mode = nix::sys::stat::Mode::from_bits_truncate(0o600);
                    nix::unistd::mkfifo(&fifo, mode).unwrap();
                }
                // Descriptor 3 is the reader that lets the write end open.
                "exec 3<>\"$1\" 2>\"$1\" 3<&-; shift; exec \"$@\""
            }
        };
        sandbox
            .command("/bin/sh")
            .args(["-c", &format!("ulimit -c 0; {redirect}"), "broken-stderr"])
            .arg(&fifo)
            .arg(program)
            .args(args)
    }
}

/// Runs in the child: log from a task, and again from a `Drop` while that
/// task unwinds. The default panic hook stays installed, as in the daemon.
fn log_to_broken_stderr() {
    assert!(
        writeln!(std::io::stderr(), "probe").is_err(),
        "stderr must be unwritable"
    );
    production_logging::init_tracing();
    assert!(tracing::enabled!(tracing::Level::INFO));

    struct LogOnDrop(Arc<AtomicBool>);
    impl Drop for LogOnDrop {
        fn drop(&mut self) {
            assert!(std::thread::panicking());
            tracing::info!("logging while unwinding");
            self.0.store(true, Ordering::SeqCst);
        }
    }
    let dropped = Arc::new(AtomicBool::new(false));
    let guard = LogOnDrop(Arc::clone(&dropped));
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let panic = runtime
        .block_on(runtime.spawn(async move {
            let _guard = guard;
            tracing::info!("logging from a task");
            panic!("intentional task panic");
        }))
        .unwrap_err()
        .into_panic();
    // A panic out of the logger would carry another message.
    assert_eq!(
        panic.downcast_ref::<&str>(),
        Some(&"intentional task panic")
    );
    assert!(dropped.load(Ordering::SeqCst));
}

#[test]
fn logger_survives_unwritable_stderr_during_unwind() {
    const NAME: &str = "frontend::logging::logger_survives_unwritable_stderr_during_unwind";
    if std::env::args().any(|arg| arg == CHILD) {
        return log_to_broken_stderr();
    }
    let mut sandbox = support::sandbox(NAME);
    let executable = std::env::current_exe().expect("test executable");
    sandbox.register_exe("logging-test", &executable);
    for stderr in BrokenStderr::ALL {
        let output = stderr
            .command(
                &sandbox,
                &executable,
                &["--exact", NAME, CHILD, "--nocapture"],
            )
            .deadline(Duration::from_secs(30))
            .run();
        assert_eq!(
            output.exit,
            Exit::Code(0),
            "{stderr:?}: {}",
            output.stdout_text()
        );
        assert!(
            output.stdout_text().contains("1 passed"),
            "{stderr:?}: the child did not run the logger: {}",
            output.stdout_text()
        );
    }
    sandbox.finish();
}

/// The binary itself: the daemon logs its start, serves requests and drains
/// normally although no line can be written.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn daemon_serves_and_stops_with_an_unwritable_stderr() {
    for stderr in BrokenStderr::ALL {
        let sandbox = support::sandbox(
            "frontend::logging::daemon_serves_and_stops_with_an_unwritable_stderr",
        );
        // Writes the shared backend configuration; starts no process.
        let _config = Backend::start(BackendKind::Builtin, &sandbox).await;
        let env = support::env_snapshot(&sandbox);
        let paths = awman::data::fs::DataPaths::from_env(&env).unwrap().daemon();
        let mut daemon = stderr
            .command(&sandbox, support::awman_exe(), &["daemon", "start"])
            .ready(Ready::FileExists(paths.server_meta_file()))
            .spawn();
        let client = DaemonClient::connect(&env)
            .unwrap()
            .with_timeout(Duration::from_secs(5));
        let status = client.call(&Request::get("/v1/status")).await.unwrap();
        assert_eq!(
            status["pid"].as_u64(),
            Some(u64::from(daemon.pid())),
            "{stderr:?}"
        );
        daemon.interrupt();
        assert_eq!(
            daemon.wait(Duration::from_secs(10)),
            Exit::Code(0),
            "{stderr:?}"
        );
        sandbox.finish();
    }
}

/// An error that cannot be printed still ends in its documented exit code,
/// not in the 101 of a panic.
#[test]
fn an_unprintable_error_keeps_its_exit_code() {
    let sandbox = support::sandbox("frontend::logging::an_unprintable_error_keeps_its_exit_code");
    let docker = sandbox.install_fake(support::fake_cli_exe(), "docker");
    awman_test_support::fakes::docker_cli_baseline(&docker);
    for stderr in BrokenStderr::ALL {
        let output = stderr
            .command(
                &sandbox,
                support::awman_exe(),
                &["config", "get", "no.such.key"],
            )
            .deadline(Duration::from_secs(20))
            .run();
        assert_eq!(output.exit, Exit::Code(1), "{stderr:?}");
    }
    sandbox.finish();
}
