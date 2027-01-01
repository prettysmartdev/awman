//! A real daemon process on private state that can be killed and started
//! again, the containers that its fake `docker` reports, and the traps that
//! hold the daemon at one point until it is killed.
use crate::support;
use awman::command::commands::api_server::owned_runtime::command_container_prefix;
use awman::command::commands::daemon::{actions::Request, client::DaemonClient};
use awman::data::execution_event::EventPayload;
use awman::data::fs::{api_db::SqliteSessionStore, api_paths::ApiPaths};
use awman_test_support::capability::{LocalGit, Loopback};
use awman_test_support::fakes::{Call, FakeCli, FakeGitHttp};
use awman_test_support::fixtures::RepoBuilder;
use awman_test_support::TestSandbox;
use awman_test_support::{leak::Leak, wait_for, wait_for_async, Exit, OwnedChild, OwnedCommand};
use serde_json::{json, Value};
use std::cell::RefCell;
use std::collections::BTreeMap;
use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::time::{Duration, Instant};

pub(super) const SESSIONS: &str = "/v1/worker/sessions";
pub(super) const COMMANDS: &str = "/v1/worker/commands";
/// Longer than any step takes on a slow machine.
pub(super) const PATIENCE: Duration = Duration::from_secs(20);
pub(super) const LONG: u64 = 600_000;
/// The prompts of the workflow's steps, which name their containers' launches.
pub(super) const FIRST: &str = "do the first step";
pub(super) const SECOND: &str = "do the second step";

const STEPS: &str = r#"
[[steps]]
name = "first"
prompt = "do the first step"

[[steps]]
name = "second"
prompt = "do the second step"
depends_on = ["first"]
"#;
const TEARDOWN: &str = r#"
[[teardown]]
type = "run_shell"
command = "echo owed-teardown"
"#;

pub(super) type Answer = (u16, Value);

pub(super) fn code((status, body): &Answer) -> (u16, &str) {
    (*status, body["code"].as_str().unwrap_or(""))
}

pub(super) fn lease(epoch: u64, ttl_ms: u64) -> Value {
    json!({"owner": format!("owner-{epoch}"), "epoch": epoch, "ttl_ms": ttl_ms})
}

pub(super) struct World {
    pub(super) s: TestSandbox,
    pub(super) docker: FakeCli,
    pub(super) seed: PathBuf,
    http: FakeGitHttp,
    daemon: Option<OwnedChild>,
    client: Option<DaemonClient>,
    /// Killed daemons, with the processes that outlived them.
    crashed: Vec<OwnedChild>,
    /// How many calls the runtime had answered when this daemon started.
    booted_at: usize,
    /// Containers that the runtime reports, and for each one that it no longer
    /// reports how many calls it had answered by then.
    listed: RefCell<Vec<String>>,
    gone: RefCell<BTreeMap<String, usize>>,
}

impl World {
    /// `token`: the remote wants this password of `alice`.
    pub(super) async fn start(id: &'static str, token: Option<&str>) -> Self {
        let mut s = support::sandbox(id);
        s.require::<LocalGit>();
        s.require::<Loopback>();
        let docker = s.install_fake(support::fake_cli_exe(), "docker");
        awman_test_support::fakes::docker_cli_baseline(&docker);
        docker.enable_docker_image_store();
        docker.on(&["build"]).stdout("image built\n");
        docker
            .on(&["info", "--format", "{{.ID}}"])
            .stdout("engine-a\n");
        docker.on(&["run", "-d"]).stdout("feedfacefeedface\n");
        docker.on(&["exec"]).stdout("phase step finished\n");
        for call in ["ps", "stop", "rm", "kill", "rmi"] {
            docker.on(&[call]);
        }
        docker.on(&["ps", "-a"]);
        let endpoint = format!("unix://{}", s.work().join("fake-engine.sock").display());
        s.env_mut().set("DOCKER_HOST", endpoint);
        // The binary under test uses a runtime only when its test says so.
        s.env_mut().set("AWMAN_TEST_DOCKER", "1");

        let repo = RepoBuilder::new(&s, "seed")
            .file("a", "a")
            .file("steps.toml", STEPS)
            .file("teardown.toml", format!("{STEPS}{TEARDOWN}"))
            .init();
        let remote = repo.bare_remote("origin");
        let seed = repo.path().to_path_buf();
        drop(repo);
        let git = |args: &[&str]| {
            let run = s.command("git").args(args).current_dir(&remote).run();
            run.assert_success();
        };
        git(&["config", "http.receivepack", "true"]);
        let hooks = remote.join("hooks");
        git(&["config", "core.hooksPath", hooks.to_str().unwrap()]);
        let http = FakeGitHttp::builder(&s, &s.root().join("remotes"));
        let http = match token {
            Some(token) => http.basic_auth("alice", token).start(),
            None => http.start(),
        };
        let config = json!({"runtime": {"kind": "docker"},
            "agents": {"auth": {"refresh": {"enabled": false}}},
            "daemon": {"features": {"engine": {"enabled": true},
                "squad": {"envPersistence": "none"},
                "worker": {"enabled": true,
                    "push": {"enabled": true, "workDirs": {"allow": [&seed]}}}}}});
        let path = awman::data::config::file::global_config_path(&support::env_snapshot(&s));
        let path = path.unwrap();
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, serde_json::to_vec(&config).unwrap()).unwrap();
        let mut world = Self {
            s,
            docker,
            seed,
            http,
            daemon: None,
            client: None,
            crashed: vec![],
            booted_at: 0,
            listed: Default::default(),
            gone: Default::default(),
        };
        world.install_git_shim();
        world.agents_finish();
        let endpoint = world.paths().daemon().local_endpoint();
        world.s.on_finish(
            "daemon endpoint",
            Box::new(move || {
                let left = endpoint.exists();
                let leak = || Leak::new("socket", endpoint.display().to_string());
                left.then(leak).into_iter().collect()
            }),
        );
        world.boot().await;
        world
    }

    pub(super) fn paths(&self) -> ApiPaths {
        ApiPaths::from_env(&support::env_snapshot(&self.s)).unwrap()
    }

    /// Start the daemon on whatever the last one left, and wait until it
    /// answers for itself: a killed one leaves its files behind.
    pub(super) async fn boot(&mut self) {
        let command = support::awman(&self.s).args(["daemon", "start"]);
        self.launch(command).await;
    }

    /// The same, with the PID file naming the very process that starts: the
    /// shell writes its PID there and becomes the daemon.
    pub(super) async fn boot_on_its_own_pid(&mut self) {
        let script = "set -eu; umask 077; echo \"$$\" > \"$1\"; exec \"$2\" daemon start";
        let command = self.s.command("sh").args(["-c", script, "sh"]);
        let command = command
            .arg(self.paths().daemon().pid_file())
            .arg(support::awman_exe());
        self.launch(command).await;
    }

    async fn launch(&mut self, command: OwnedCommand) {
        assert!(self.daemon.is_none());
        self.booted_at = self.docker.calls().len();
        let shim = self.s.root().join("shim");
        let mut env = self.s.env().clone();
        env.prepend_path(&shim);
        let daemon = command.envs(&env).spawn();
        let env = support::env_snapshot(&self.s);
        let pid = u64::from(daemon.pid());
        // It answers a little before it has started: it still holds its startup
        // lock, and a kill then would be one in the middle of a start.
        daemon.wait_for_stderr("awman daemon listening", PATIENCE);
        self.daemon = Some(daemon);
        let client = wait_for_async("the daemon answers", PATIENCE, || async {
            let client = DaemonClient::discover(&env).ok().flatten()?;
            let client = client.with_timeout(Duration::from_secs(10));
            let status = client.call(&Request::get("/v1/status")).await.ok()?;
            (status["pid"].as_u64() == Some(pid)).then_some(client)
        })
        .await;
        self.client = Some(client);
    }

    /// SIGKILL to the daemon alone, as a crash: a runtime client that it had
    /// started lives on.
    pub(super) fn crash(&mut self) {
        let mut daemon = self.daemon.take().expect("a running daemon");
        self.client = None;
        assert_eq!(daemon.crash(), Exit::Signal(9));
        self.crashed.push(daemon);
    }

    pub(super) fn pid(&self) -> u32 {
        self.daemon.as_ref().expect("a running daemon").pid()
    }

    /// It was told to stop, and exits by itself.
    pub(super) fn stopped(&mut self) {
        let mut daemon = self.daemon.take().expect("a running daemon");
        self.client = None;
        assert_eq!(daemon.wait(PATIENCE), Exit::Code(0));
    }

    pub(super) async fn crash_and_boot(&mut self) {
        self.crash();
        self.boot().await;
    }

    /// Whether a process that a killed daemon had started still runs.
    pub(super) fn has_survivors(&self) -> bool {
        self.crashed.iter().any(OwnedChild::has_survivors)
    }

    /// What the daemon has written to its error output, for a failure.
    pub(super) fn log(&self) -> String {
        self.daemon
            .as_ref()
            .map(OwnedChild::stderr_so_far)
            .unwrap_or_default()
    }

    /// A clean end: the daemon stops by itself and nothing is left.
    pub(super) async fn finish(mut self) {
        self.docker.release();
        wait_for("the survivors ended", PATIENCE, || {
            (!self.has_survivors()).then_some(())
        });
        let mut daemon = self.daemon.take().expect("a running daemon");
        daemon.interrupt();
        assert_eq!(daemon.wait(PATIENCE), Exit::Code(0));
        self.crashed.clear();
        drop(self.http);
        self.s.finish();
    }

    // --- Requests, over the owner's local socket ---

    pub(super) async fn ask(&self, method: &str, target: &str, body: Option<Value>) -> Answer {
        let (path, query) = target.split_once('?').unwrap_or((target, ""));
        let mut request = Request::new(method, path, body);
        for (key, value) in query.split('&').filter_map(|pair| pair.split_once('=')) {
            request = request.with_query(key, value);
        }
        let client = self.client.as_ref().expect("a running daemon");
        let answer = client.send(&request).await.unwrap();
        (answer.status, answer.body)
    }

    /// A session that is ready. `extra` goes on top of a local one.
    pub(super) async fn session(&self, epoch: Option<u64>, extra: Value) -> String {
        let mut body = json!({"session_type": "local", "workdir": self.seed});
        if let Some(epoch) = epoch {
            body["lease"] = lease(epoch, LONG);
        }
        if extra.get("session_type").is_some() {
            body.as_object_mut().unwrap().remove("workdir");
        }
        super::super::support::merge(&mut body, extra);
        let (status, created) = self.ask("POST", SESSIONS, Some(body)).await;
        assert_eq!(status, 201, "{created}");
        let id = created["id"].as_str().unwrap().to_owned();
        let path = format!("{SESSIONS}/{id}");
        wait_for_async("the session is ready", PATIENCE, || async {
            let (_, session) = self.ask("GET", &path, None).await;
            assert_ne!(session["setup_status"], "failed", "{session}");
            (session["setup_status"] == "ready").then_some(())
        })
        .await;
        id
    }

    /// What makes a session remote, with its commands' work pushed.
    pub(super) fn pushed(&self) -> Value {
        json!({"session_type": "remote", "repo_url": self.http.url("origin.git"),
            "branch": "work", "push": true})
    }

    pub(super) async fn submit(&self, body: &Value) -> String {
        let (status, created) = self.ask("POST", COMMANDS, Some(body.clone())).await;
        assert_eq!(status, 202, "{created}");
        created["id"].as_str().unwrap().to_owned()
    }

    /// The same with an `Idempotency-Key`, so that awman keeps a record of it.
    pub(super) async fn submit_with_key(&self, key: &str, body: &Value) -> String {
        let socket = self.paths().daemon().local_endpoint();
        let client = reqwest::Client::builder().no_proxy().unix_socket(socket);
        let request = client
            .build()
            .unwrap()
            .post(format!("http://awman{COMMANDS}"));
        let request = request.header("Idempotency-Key", key).json(body);
        let answer = request.send().await.unwrap();
        let (status, created) = (answer.status(), answer.json::<Value>().await.unwrap());
        assert_eq!(status, 202, "{created}");
        created["id"].as_str().unwrap().to_owned()
    }

    /// Submit it once the session is not held by an old container any more.
    pub(super) async fn submit_when_free(&self, body: &Value) -> String {
        wait_for_async("the session takes a command", PATIENCE, || async {
            let answer = self.ask("POST", COMMANDS, Some(body.clone())).await;
            if code(&answer) == (409, "session_cleanup_pending") {
                return None;
            }
            assert_eq!(answer.0, 202, "{}", answer.1);
            Some(answer.1["id"].as_str().unwrap().to_owned())
        })
        .await
    }

    pub(super) async fn view(&self, command: &str) -> Value {
        self.ask("GET", &format!("{COMMANDS}/{command}"), None)
            .await
            .1
    }

    pub(super) async fn until(
        &self,
        command: &str,
        what: &str,
        ready: impl Fn(&Value) -> bool,
    ) -> Value {
        let started = Instant::now();
        wait_for_async(what, PATIENCE * 2, || async {
            let value = self.view(command).await;
            if !ready(&value) && started.elapsed() > PATIENCE {
                let calls = self.docker.calls();
                let calls: Vec<_> = calls.iter().map(|call| call.argv.join(" ")).collect();
                let log = self.log();
                panic!("not in {PATIENCE:?}: {what}\n{value}\n{calls:#?}\n{log}");
            }
            Some(value).filter(|value| ready(value))
        })
        .await
    }

    /// The command has its final status, and nothing of it is left to clean.
    pub(super) async fn settled(&self, command: &str) -> Value {
        self.until(command, "the command has ended and is cleaned up", |v| {
            is_final(v) && v.get("cleanup_status").is_none()
        })
        .await
    }

    /// How often the end of the command was published.
    pub(super) fn terminal_events(&self, session: &str, command: &str) -> usize {
        let events = self.paths().read_command_events(session, command);
        let done = |payload: &EventPayload| matches!(payload, EventPayload::Done);
        events.iter().filter(|event| done(&event.payload)).count()
    }

    // --- The runtime ---

    /// Agents run until they are released one by one, or killed.
    pub(super) fn agents_wait(&self) {
        self.docker
            .on(&["run", "--rm"])
            .read_stdin()
            .hold_until_released();
    }

    pub(super) fn agents_finish(&self) {
        let run = self.docker.on(&["run", "--rm"]).read_stdin();
        run.stdout("agent finished\n");
    }

    /// Whether the runtime answers when it is asked for its containers.
    pub(super) fn answers(&self, answers: bool) {
        if answers {
            self.write_listing();
        } else {
            let listing = self.docker.on(&["ps", "-a"]);
            listing
                .stderr("Cannot connect to the Docker daemon\n")
                .exit(1);
        }
    }

    /// Every launch of an agent for the command, by its place in the call log.
    pub(super) fn launches(&self, command: &str) -> Vec<(usize, Call)> {
        let prefix = command_container_prefix(command);
        let calls = self.docker.calls().into_iter().enumerate();
        calls
            .filter(|(_, call)| call.argv.starts_with(&["run".into(), "--rm".into()]))
            .filter(|(_, call)| call.argv.iter().any(|arg| arg.starts_with(&prefix)))
            .collect()
    }

    /// The command's agent number `n`, once it runs and is held.
    pub(super) async fn agent(&self, command: &str, n: usize) -> Agent {
        let what = format!("agent {n} of the command runs");
        let run = wait_for_async(&what, PATIENCE, || async {
            let launches = self.launches(command);
            launches.into_iter().nth(n - 1).filter(|(_, run)| run.held)
        });
        let (_, run) = run.await;
        Agent {
            container: name_of(&run).to_owned(),
            run,
        }
    }

    /// The call that is held now and starts with this argument.
    pub(super) async fn held(&self, first: &str) -> Call {
        let what = format!("`docker {first}` is held");
        wait_for_async(&what, PATIENCE, || async {
            let mut calls = self.docker.calls().into_iter();
            calls.find(|call| {
                call.argv.starts_with(&[first.into()]) && call.held && call.exit.is_none()
            })
        })
        .await
    }

    /// From now on the runtime reports this container in every listing, also
    /// after it said that it removed it.
    pub(super) fn list(&self, container: &str) {
        self.listed.borrow_mut().push(container.to_owned());
        self.write_listing();
    }

    /// The runtime reports it as gone.
    pub(super) fn unlist(&self, container: &str) {
        self.listed.borrow_mut().retain(|name| name != container);
        let asked = self.docker.calls().len();
        self.gone.borrow_mut().insert(container.into(), asked);
        self.write_listing();
    }

    fn write_listing(&self) {
        let listed = self.listed.borrow();
        let line =
            |name: &String| format!("{name}\t{name}\timage\t2026-01-01 00:00:00 +0000 UTC\n");
        let text: String = listed.iter().map(line).collect();
        self.docker.on(&["ps", "-a"]).stdout(&text);
    }

    /// After how many calls the container was reported as gone.
    pub(super) fn gone_after(&self, container: &str) -> usize {
        self.gone.borrow()[container]
    }

    /// Wait until this daemon has looked for the command's containers `n` times.
    pub(super) async fn looked_for(&self, command: &str, n: usize) {
        let filter = format!("name={}", command_container_prefix(command));
        wait_for_async("awman looks for the containers", PATIENCE, || async {
            let calls = self.docker.calls();
            let looks = calls[self.booted_at..].iter();
            let looks = looks.filter(|call| call.argv.contains(&filter));
            (looks.count() >= n).then_some(())
        })
        .await;
    }

    /// The runtime can't remove this container, and says so.
    pub(super) fn keep(&self, container: &str) {
        self.list(container);
        let refused = self.docker.on(&["rm"]).ending_with(&[container]);
        refused.stderr("permission denied\n").exit(1);
    }

    /// Its container is gone, and with it its `docker run`.
    pub(super) fn end(&self, agent: &Agent) {
        self.docker.release_call(&agent.run);
        let removed = self.docker.on(&["rm"]).ending_with(&[&agent.container]);
        removed.stderr("Error: No such container\n").exit(1);
        self.unlist(&agent.container);
    }

    pub(super) async fn claim(&self, session: &str, epoch: u64, ttl_ms: u64) -> Answer {
        let path = format!("{SESSIONS}/{session}/lease");
        self.ask("PUT", &path, Some(lease(epoch, ttl_ms))).await
    }

    /// Wait until this daemon has told the runtime `n` times to stop, kill or
    /// remove the container.
    pub(super) async fn removed(&self, container: &str, n: usize) {
        let stops = |call: &&Call| {
            ["stop", "kill", "rm"]
                .iter()
                .any(|name| call.argv.starts_with(&[(*name).into()]))
                && call.argv.iter().any(|arg| arg == container)
        };
        wait_for_async("awman removes the container", PATIENCE, || async {
            let calls = self.docker.calls();
            let stops = calls[self.booted_at..].iter().filter(stops);
            (stops.count() >= n).then_some(())
        })
        .await;
    }

    /// Runs of the owed teardown step.
    pub(super) fn teardowns(&self) -> Vec<usize> {
        let calls = self.docker.calls().into_iter().enumerate();
        calls
            .filter(|(_, call)| call.argv.starts_with(&["exec".into()]))
            .filter(|(_, call)| call.argv.iter().any(|arg| arg.contains("owed-teardown")))
            .map(|(at, _)| at)
            .collect()
    }

    // --- Traps ---

    fn fifo(&self, name: &str) -> PathBuf {
        self.s.root().join(name)
    }

    /// The daemon's Git is a script that can be held where awman looks at the
    /// result of a command: after its agent and before its end is recorded.
    fn install_git_shim(&self) {
        let shim = self.s.root().join("shim");
        std::fs::create_dir(&shim).unwrap();
        let (fifo, held) = (self.fifo("git-fifo"), self.fifo("git-held"));
        let path = self.s.env().get_str("PATH").unwrap().to_owned();
        let text = format!(
            "#!/bin/sh\nPATH='{path}'\ncase \" $* \" in *' ls-files --others '*)\n\
             if [ -p '{0}' ]; then : > '{1}'; read line < '{0}'; fi;; esac\nexec git \"$@\"\n",
            fifo.display(),
            held.display()
        );
        let git = shim.join("git");
        std::fs::write(&git, text).unwrap();
        std::fs::set_permissions(&git, std::fs::Permissions::from_mode(0o700)).unwrap();
    }

    pub(super) fn hold_results(&self) {
        mkfifo(&self.fifo("git-fifo"));
    }

    pub(super) fn wait_for_result(&self) {
        let held = self.fifo("git-held");
        wait_for("awman looks at the result", PATIENCE, || {
            held.exists().then_some(())
        });
    }

    pub(super) fn release_results(&self) {
        open_fifo(&self.fifo("git-fifo"));
    }

    /// How many pushes the remote has taken, and requests it was sent.
    pub(super) fn remote_calls(&self) -> (usize, usize) {
        (self.http.receive_packs(), self.http.requests().len())
    }

    /// The remote holds every push that arrives.
    pub(super) fn hold_pushes(&self) {
        self.hold_in_hook("pre-receive");
    }

    /// The same, once the remote has the pushed commits.
    pub(super) fn hold_landed_pushes(&self) {
        self.hold_in_hook("post-receive");
    }

    /// The remote takes the first push once the second has arrived, and looks
    /// at the second once it has the first. The returned file is there when
    /// the first has arrived.
    pub(super) fn let_the_first_push_land_during_the_second(&self) -> PathBuf {
        let first = self.fifo("push-1");
        let second = self.fifo("push-2");
        // It starts in the repository.
        self.install_hook(
            "pre-receive",
            &format!(
                "if mkdir '{0}' 2>/dev/null; then wait_for='{1}'\n\
                 else : > '{1}'; wait_for=\"$(git rev-parse --absolute-git-dir)/refs/heads/work\"; fi\n\
                 while [ ! -e \"$wait_for\" ]; do sleep 0.05; done\n",
                first.display(),
                second.display()
            ),
        );
        first
    }

    fn hold_in_hook(&self, name: &str) {
        let (fifo, held) = (self.fifo("push-fifo"), self.fifo("push-held"));
        mkfifo(&fifo);
        self.install_hook(
            name,
            &format!(
                "if [ -p '{0}' ]; then : > '{1}'; read line < '{0}'; fi\n",
                fifo.display(),
                held.display()
            ),
        );
    }

    fn install_hook(&self, name: &str, script: &str) {
        let hooks = self.s.root().join("remotes/origin.git/hooks");
        std::fs::create_dir_all(&hooks).unwrap();
        let hook = hooks.join(name);
        std::fs::write(&hook, format!("#!/bin/sh\n{script}exit 0\n")).unwrap();
        std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    pub(super) fn wait_for_push(&self) {
        let held = self.fifo("push-held");
        wait_for("the push has arrived", PATIENCE, || {
            held.exists().then_some(())
        });
    }

    pub(super) fn release_pushes(&self) {
        open_fifo(&self.fifo("push-fifo"));
    }

    /// The daemon can't write the end of a command into its row, so what it
    /// recorded before that is all there is.
    pub(super) fn refuse_final_rows(&self, refuse: bool) {
        let db = rusqlite::Connection::open(self.paths().db_path()).unwrap();
        db.execute_batch(if refuse {
            "CREATE TRIGGER held_row BEFORE UPDATE OF status ON commands \
             WHEN NEW.status NOT IN ('queued', 'running') \
             BEGIN SELECT RAISE(ABORT, 'held by the test'); END;"
        } else {
            "DROP TRIGGER held_row;"
        })
        .unwrap();
    }

    /// The database of a daemon that does not run.
    pub(super) fn store(&self) -> SqliteSessionStore {
        assert!(self.daemon.is_none());
        SqliteSessionStore::open_from_paths(&self.paths()).unwrap()
    }
}

/// An agent that the fake runtime holds, as its `docker run`.
pub(super) struct Agent {
    pub(super) container: String,
    pub(super) run: Call,
}

pub(super) fn is_final(command: &Value) -> bool {
    ["done", "error", "cancelled"].contains(&command["status"].as_str().unwrap_or(""))
}

pub(super) fn name_of(run: &Call) -> &str {
    &run.argv[run.argv.iter().position(|arg| arg == "--name").unwrap() + 1]
}

fn mkfifo(path: &std::path::Path) {
    nix::unistd::mkfifo(path, nix::sys::stat::Mode::from_bits_truncate(0o600)).unwrap();
}

/// Let whoever reads it go on, and nobody wait there again.
fn open_fifo(path: &std::path::Path) {
    // Open for both, so that it never waits for a reader.
    let mut fifo = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(path)
        .unwrap();
    std::fs::remove_file(path).unwrap();
    writeln!(fifo).unwrap();
    // The line is lost with the last end of the pipe.
    std::mem::forget(fifo);
}
