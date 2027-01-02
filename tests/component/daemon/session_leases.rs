//! Sessions that an external owner holds under a lease: who may use one, and
//! that the work of an owner that is gone is gone too, before the next owner's
//! starts.
#![cfg(unix)]
use super::lease_exec::{Host, Options};
use super::support::{Api, Served};
use awman::command::commands::api_server::owned_runtime::command_container_prefix;
use awman::data::command_cleanups::CommandCleanupStore;
use awman::data::command_status::{CancelReason, OnRestart};
use awman::data::fs::api_db::{CommandTerms, SqliteSessionStore};
use awman::data::fs::api_paths::ApiPaths;
use awman::data::ids::CommandId;
use awman::data::worker::lease_store::LeaseStore;
use awman::data::worker::owner_leases::OwnerLeaseState;
use awman_test_support::fakes::{Call, FakeCli};
use awman_test_support::wait_for_async;
use serde_json::{json, Value};
use std::sync::Arc;
use std::time::{Duration, Instant};

const SESSIONS: &str = "/v1/worker/sessions";
const COMMANDS: &str = "/v1/worker/commands";
const LONG: u64 = 600_000;
/// Longer than any step takes on a slow machine.
const PATIENCE: Duration = Duration::from_secs(40);

struct World {
    host: Host,
    owner: Option<Served>,
}

type Answer = (u16, Value);

fn code((status, body): &Answer) -> (u16, &str) {
    (*status, body["code"].as_str().unwrap_or(""))
}

impl World {
    async fn start(id: &'static str, rules: impl FnOnce(&FakeCli)) -> Self {
        let options = Options {
            pull: false,
            push_sessions: true,
            ..Options::default()
        };
        let mut world = Self {
            host: Host::start(id, options, |_| {}, rules).await,
            owner: None,
        };
        world.listen().await;
        world
    }

    async fn listen(&mut self) {
        let owner = self.host.api().serve_owner_on_private_address(&self.host.s);
        self.owner = Some(owner.await);
    }

    async fn stop(&mut self) {
        self.owner.take().unwrap().stop().await;
        self.host.stop().await;
    }

    async fn boot(&mut self) {
        let api = Api::restart_with_config(&self.host.s, self.host.config.clone());
        self.host.server = Some(api.await);
        self.listen().await;
    }

    async fn finish(mut self) {
        self.owner.take().unwrap().stop().await;
        self.host.finish(|_, _| {}).await;
    }

    async fn ask(&self, method: &str, path: &str, body: Option<Value>) -> Answer {
        let base = &self.owner.as_ref().unwrap().base;
        let api = self.host.api();
        api.request_at(base, method, path, None, None, body).await
    }

    /// Submit a command with an `Idempotency-Key`.
    async fn submit_with_key(&self, key: &str, body: &Value) -> Answer {
        let base = &self.owner.as_ref().unwrap().base;
        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        let request = client.post(format!("{base}{COMMANDS}")).json(body);
        let request = request.header("Idempotency-Key", key);
        let answer = request.send().await.unwrap();
        (answer.status().as_u16(), answer.json().await.unwrap())
    }

    /// The same request with a network key.
    async fn network_ask(&self, method: &str, path: &str, body: Option<Value>) -> Answer {
        let key = Some(self.host.key.as_str());
        self.host.api().request(method, path, key, None, body).await
    }

    fn body(&self, extra: Value) -> Value {
        let mut body = json!({"session_type": "local", "workdir": self.host.seed});
        super::support::merge(&mut body, extra);
        body
    }

    async fn create(&self, extra: Value) -> String {
        let (status, created) = self.ask("POST", SESSIONS, Some(self.body(extra))).await;
        assert_eq!(status, 201, "{created}");
        created["id"].as_str().unwrap().to_owned()
    }

    async fn ready(&self, epoch: Option<u64>) -> String {
        let lease = epoch.map(|epoch| json!({"lease": lease(epoch, LONG)}));
        let id = self.create(lease.unwrap_or(json!({}))).await;
        self.session_until(&id, "it is ready", |s| s["setup_status"] == "ready")
            .await;
        id
    }

    async fn session(&self, id: &str) -> Value {
        self.ask("GET", &format!("{SESSIONS}/{id}"), None).await.1
    }

    async fn session_until(&self, id: &str, what: &str, done: impl Fn(&Value) -> bool) -> Value {
        wait_for_async(what, PATIENCE, || async {
            Some(self.session(id).await).filter(|value| done(value))
        })
        .await
    }

    async fn claim(&self, id: &str, lease: Value) -> Answer {
        let path = format!("{SESSIONS}/{id}/lease");
        self.ask("PUT", &path, Some(lease)).await
    }

    async fn release(&self, id: &str, epoch: u64) -> Answer {
        let path = format!("{SESSIONS}/{id}/lease?epoch={epoch}");
        self.ask("DELETE", &path, None).await
    }

    async fn submit(&self, session: &str, epoch: Option<u64>) -> Answer {
        self.ask("POST", COMMANDS, Some(prompt(session, epoch)))
            .await
    }

    async fn run(&self, session: &str, epoch: u64) -> String {
        let (status, created) = self.submit(session, Some(epoch)).await;
        assert_eq!(status, 202, "{created}");
        created["id"].as_str().unwrap().to_owned()
    }

    async fn ended(&self, command: &str) -> Value {
        let path = format!("{COMMANDS}/{command}");
        wait_for_async("the command ended", PATIENCE, || async {
            let (_, value) = self.ask("GET", &path, None).await;
            let live = ["queued", "running"].contains(&value["status"].as_str().unwrap());
            (!live).then_some(value)
        })
        .await
    }

    /// The command was cancelled by the end of its lease, for this reason.
    async fn assert_cancelled(&self, command: &str, reason: &str) {
        let value = self.ended(command).await;
        let failure = &value["result"]["failure"]["code"];
        assert_eq!(
            (&value["status"], failure),
            (&json!("cancelled"), &json!(reason)),
            "{value}"
        );
    }

    /// The agent of a command, once it runs.
    async fn agent(&self, command: &str) -> Call {
        wait_for_async("its agent runs", PATIENCE, || async {
            self.launches(command).into_iter().next()
        })
        .await
    }

    fn launches(&self, command: &str) -> Vec<Call> {
        let prefix = command_container_prefix(command);
        let mut runs = self.host.runs();
        runs.retain(|run| run.argv.iter().any(|arg| arg.starts_with(&prefix)));
        runs
    }

    /// The database of a daemon that does not run.
    fn store(&self) -> Arc<SqliteSessionStore> {
        assert!(self.host.server.is_none());
        let env = crate::support::env_snapshot(&self.host.s);
        let paths = ApiPaths::from_env(&env).unwrap();
        Arc::new(SqliteSessionStore::open_from_paths(&paths).unwrap())
    }

    fn leases(&self) -> LeaseStore {
        LeaseStore::open(self.store()).unwrap()
    }
}

fn lease(epoch: u64, ttl_ms: u64) -> Value {
    json!({"owner": format!("owner-{epoch}"), "epoch": epoch, "ttl_ms": ttl_ms})
}

fn prompt(session: &str, epoch: Option<u64>) -> Value {
    let mut body = json!({"session_id": session, "subcommand": "exec prompt",
        "args": ["--agent", "claude", "say hello"]});
    if let Some(epoch) = epoch {
        body["lease_epoch"] = json!(epoch);
    }
    body
}

fn name_of(run: &Call) -> &str {
    &run.argv[run.argv.iter().position(|arg| arg == "--name").unwrap() + 1]
}

/// The runtime lists the container of `run`, which goes on running.
fn list(docker: &FakeCli, run: &Call) {
    let name = name_of(run);
    let line = format!("{name}\t{name}\timage\t2026-01-01 00:00:00 +0000 UTC\n");
    docker.on(&["ps", "-a"]).stdout(&line);
}

/// It can be removed from now on, which ends its process.
fn removable(docker: &FakeCli) {
    docker.on(&["rm"]).touch(&docker.dir().join("release"));
}

/// Nothing is listed any more, and the next agent is held again.
fn forget(docker: &FakeCli) {
    docker.on(&["ps", "-a"]);
    let _ = std::fs::remove_file(docker.dir().join("release"));
}

fn removals(docker: &FakeCli, run: &Call) -> usize {
    let kill = ["rm", "-f", name_of(run)];
    let calls = docker.calls();
    calls.iter().filter(|call| call.argv == kill).count()
}

fn held(docker: &FakeCli) {
    docker.on(&["run"]).hold_until_released();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn only_the_current_owner_uses_a_leased_session() {
    let w = World::start(
        "daemon::session_leases::only_the_current_owner_uses_a_leased_session",
        |_| {},
    )
    .await;
    for (broken, value) in [
        ("owner", json!("")),
        ("owner", json!("x".repeat(201))),
        ("owner", json!("a\u{1b}[2Jb")),
        ("owner", json!("a\nb")),
        ("epoch", json!(-1)),
        ("epoch", json!(1.5)),
        ("epoch", json!(1u64 << 53)),
        ("ttl_ms", json!(1999)),
        ("ttl_ms", json!(600_001)),
    ] {
        let mut body = lease(1, LONG);
        body[broken] = value;
        let answer = w
            .ask("POST", SESSIONS, Some(w.body(json!({"lease": body}))))
            .await;
        assert_eq!(code(&answer), (400, "invalid_request"), "{body}");
    }

    let body = w.body(json!({"lease": lease(5, LONG)}));
    let (status, created) = w.ask("POST", SESSIONS, Some(body)).await;
    assert_eq!(status, 201, "{created}");
    let id = created["id"].as_str().unwrap().to_owned();
    w.session_until(&id, "it is ready", |s| s["setup_status"] == "ready")
        .await;
    let seen = w.session(&id).await["lease"].clone();
    assert_eq!(seen, created["lease"]);
    assert_eq!(
        (&seen["owner"], &seen["epoch"], seen.get("state")),
        (&json!("owner-5"), &json!(5), None)
    );

    // Every use of the session but the current owner's is refused.
    let lost = (409, "lease_lost");
    let required = (409, "lease_required");
    assert_eq!(code(&w.submit(&id, None).await), required);
    for epoch in [4, 6] {
        assert_eq!(code(&w.submit(&id, Some(epoch)).await), lost);
        assert_eq!(code(&w.release(&id, epoch).await), lost);
        let close = format!("{SESSIONS}/{id}?epoch={epoch}");
        assert_eq!(code(&w.ask("DELETE", &close, None).await), lost);
    }
    let path = format!("{SESSIONS}/{id}");
    assert_eq!(code(&w.ask("DELETE", &path, None).await), required);
    let bare = format!("{path}/lease");
    assert_eq!(code(&w.ask("DELETE", &bare, None).await), required);
    assert_eq!(code(&w.claim(&id, lease(4, LONG)).await), lost);
    let mut other = lease(5, LONG);
    other["owner"] = json!("someone else");
    assert_eq!(code(&w.claim(&id, other).await), lost);

    // A refusal is not kept for the key: with the right epoch, or once the
    // lease is right, the same key works. A replay launches nothing.
    let early = prompt(&id, Some(6));
    let current = prompt(&id, Some(5));
    assert_eq!(code(&w.submit_with_key("key-1", &early).await), lost);
    let (status, first) = w.submit_with_key("key-1", &current).await;
    assert_eq!(status, 202, "{first}");
    let command = first["id"].as_str().unwrap();
    assert_eq!(w.ended(command).await["status"], "done");

    // Renewed by the same owner, taken over by a higher epoch.
    let (status, renewed) = w.claim(&id, lease(5, LONG)).await;
    assert_eq!((status, &renewed["stopping"]), (200, &json!([])));
    assert!(renewed["expires_at"].as_str() > seen["expires_at"].as_str());
    assert_eq!(w.claim(&id, lease(6, LONG)).await.0, 200);
    assert_eq!(code(&w.claim(&id, lease(5, LONG)).await), lost);
    assert_eq!(code(&w.submit(&id, Some(5)).await), lost);
    let (status, replay) = w.submit_with_key("key-1", &current).await;
    assert_eq!((status, &replay["id"]), (202, &first["id"]));
    assert_eq!(w.launches(command).len(), 1);

    // Released, it is a session without an owner, which has still seen epoch 6.
    let (status, released) = w.release(&id, 6).await;
    assert_eq!((status, &released["state"]), (200, &json!("released")));
    assert_eq!(w.release(&id, 6).await.0, 200);
    assert_eq!(w.session(&id).await["lease"]["state"], "released");
    assert_eq!(code(&w.submit(&id, Some(6)).await), lost);
    assert_eq!(code(&w.claim(&id, lease(5, LONG)).await), lost);
    assert_eq!(code(&w.claim(&id, lease(6, LONG)).await), lost);
    let (status, plain) = w.submit(&id, None).await;
    assert_eq!(status, 202, "{plain}");
    w.ended(plain["id"].as_str().unwrap()).await;
    assert_eq!(w.claim(&id, lease(7, LONG)).await.0, 200);
    let close = format!("{path}?epoch=7");
    let (status, closed) = w.ask("DELETE", &close, None).await;
    assert_eq!((status, &closed["status"]), (200, &json!("closed")));
    assert_eq!(w.ask("DELETE", &close, None).await.0, 200);
    let gone = w.claim(&id, lease(8, LONG)).await;
    assert_eq!(code(&gone), (404, "session_not_found"));
    let never = w.ready(None).await;
    assert_eq!(code(&w.submit(&never, Some(1)).await), lost);
    w.finish().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_run_names_the_epoch_of_its_session() {
    let w = World::start(
        "daemon::session_leases::a_run_names_the_epoch_of_its_session",
        |_| {},
    )
    .await;
    let run = |session: Value, command: Value| {
        let mut full = json!({"subcommand": "exec prompt", "args": ["--agent", "claude", "hi"]});
        super::support::merge(&mut full, command);
        let body = json!({"session": w.body(session), "command": full, "close_on_finish": true});
        w.ask("POST", "/v1/worker/runs", Some(body))
    };
    let leased = json!({"lease": lease(3, LONG)});
    for (session, command) in [
        (leased.clone(), json!({})),
        (leased.clone(), json!({"lease_epoch": 4})),
        (json!({}), json!({"lease_epoch": 3})),
    ] {
        let answer = run(session, command).await;
        assert_eq!(code(&answer), (400, "invalid_request"), "{answer:?}");
    }
    let (status, admitted) = run(leased, json!({"lease_epoch": 3})).await;
    assert_eq!(status, 202, "{admitted}");
    let command = admitted["command_id"].as_str().unwrap();
    assert_eq!(w.ended(command).await["status"], "done");
    // awman's own close of a one-shot session needs no epoch.
    let id = admitted["session_id"].as_str().unwrap();
    w.session_until(id, "it is closed", |s| s["status"] == "closed")
        .await;
    w.finish().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_network_key_can_only_read_a_leased_session() {
    let w = World::start(
        "daemon::session_leases::a_network_key_can_only_read_a_leased_session",
        held,
    )
    .await;
    let id = w.ready(Some(1)).await;
    let plain = w.ready(None).await;
    let command = w.run(&id, 1).await;
    let run = w.agent(&command).await;
    let (path, forbidden) = (format!("{SESSIONS}/{id}"), (403, "forbidden"));
    let runs = json!({"session": w.body(json!({"lease": lease(1, LONG)})),
        "command": {"subcommand": "exec prompt", "args": ["hi"], "lease_epoch": 1}});
    for (method, path, body, expected) in [
        (
            "PUT",
            format!("{path}/lease"),
            Some(lease(2, LONG)),
            forbidden,
        ),
        ("DELETE", format!("{path}/lease?epoch=1"), None, forbidden),
        (
            "POST",
            SESSIONS.into(),
            Some(w.body(json!({"lease": lease(1, LONG)}))),
            forbidden,
        ),
        ("POST", "/v1/worker/runs".into(), Some(runs), forbidden),
        (
            "POST",
            COMMANDS.into(),
            Some(prompt(&id, Some(1))),
            forbidden,
        ),
        (
            "POST",
            COMMANDS.into(),
            Some(prompt(&plain, Some(1))),
            forbidden,
        ),
        (
            "POST",
            COMMANDS.into(),
            Some(prompt(&id, None)),
            (409, "lease_required"),
        ),
        ("DELETE", path.clone(), None, (409, "lease_required")),
        ("DELETE", format!("{path}?epoch=1"), None, forbidden),
        (
            "POST",
            format!("{COMMANDS}/{command}/cancel"),
            None,
            forbidden,
        ),
        (
            "POST",
            format!("{path}/snapshots"),
            Some(json!({"lease_epoch": 1})),
            forbidden,
        ),
    ] {
        let answer = w.network_ask(method, &path, body).await;
        assert_eq!(code(&answer), expected, "{method} {path}: {}", answer.1);
    }
    let (status, seen) = w.network_ask("GET", &path, None).await;
    assert_eq!((status, &seen["lease"]["epoch"]), (200, &json!(1)));
    assert_eq!(w.launches(&command).len(), 1);

    // The local user can cancel one command and keep the lease.
    list(&w.host.docker, &run);
    let docker = &w.host.docker;
    docker.on(&["stop"]).touch(&docker.dir().join("release"));
    let cancel = format!("{COMMANDS}/{command}/cancel");
    assert_eq!(w.ask("POST", &cancel, None).await.0, 202);
    w.assert_cancelled(&command, "cancelled").await;
    assert_eq!(w.session(&id).await["lease"].get("state"), None);
    w.finish().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_work_of_an_owner_that_stops_renewing_is_gone_within_two_seconds() {
    let w = World::start(
        "daemon::session_leases::the_work_of_an_owner_that_stops_renewing_is_gone_within_two_seconds",
        held,
    )
    .await;
    let docker = &w.host.docker;
    let id = w.ready(Some(1)).await;
    let command = w.run(&id, 1).await;
    let run = w.agent(&command).await;
    let queued = w.run(&id, 1).await;
    list(docker, &run);
    removable(docker);

    let ttl = Duration::from_secs(2);
    assert_eq!(w.claim(&id, lease(1, 2000)).await.0, 200);
    let renewed = Instant::now();
    wait_for_async("its container is killed", PATIENCE, || async {
        (removals(docker, &run) > 0).then_some(())
    })
    .await;
    let gone = renewed.elapsed();
    assert!(gone < ttl + Duration::from_secs(2), "after {gone:?}");
    // From before the answer to the renewal, so the lease may end earlier.
    assert!(gone > ttl / 2, "a live lease ended after {gone:?}");
    w.assert_cancelled(&command, "lease_expired").await;
    w.assert_cancelled(&queued, "lease_expired").await;
    assert_eq!(w.launches(&queued).len(), 0);
    assert_eq!(w.session(&id).await["lease"]["state"], "expired");

    // Nobody but a new owner can use it, and the old one can't come back.
    assert_eq!(code(&w.submit(&id, None).await), (409, "lease_required"));
    let lost = (409, "lease_lost");
    assert_eq!(code(&w.submit(&id, Some(1)).await), lost);
    assert_eq!(code(&w.claim(&id, lease(1, LONG)).await), lost);
    assert_eq!(w.claim(&id, lease(2, LONG)).await.0, 200);
    w.host.docker.on(&["run"]).stdout("agent finished\n");
    let next = w.run(&id, 2).await;
    assert_eq!(w.ended(&next).await["status"], "done");
    w.finish().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_new_owners_command_waits_until_the_last_owners_container_is_gone() {
    let w = World::start(
        "daemon::session_leases::a_new_owners_command_waits_until_the_last_owners_container_is_gone",
        held,
    )
    .await;
    let docker = &w.host.docker;
    let id = w.ready(Some(1)).await;
    let mut command = w.run(&id, 1).await;
    for epoch in 2..=4 {
        let run = w.agent(&command).await;
        // Listed, and not to be removed for now. Its process ends all the
        // same, so that only the runtime still knows about it.
        list(docker, &run);
        docker
            .on(&["rm"])
            .stderr("permission denied\n")
            .exit(1)
            .touch(&docker.dir().join("release"));
        docker.on(&["stop"]).exit(1);
        let (status, taken) = w.claim(&id, lease(epoch, LONG)).await;
        assert_eq!(status, 200, "{taken}");
        assert_eq!(taken["stopping"], json!([command]));
        w.assert_cancelled(&command, "lease_lost").await;
        // Either it is refused until the session is free, or it waits.
        let pending = wait_for_async("the stop is not confirmed", PATIENCE, || async {
            let answer = w.submit(&id, Some(epoch)).await;
            match answer.0 {
                202 => Some(Some(answer.1["id"].as_str().unwrap().to_owned())),
                _ => {
                    assert_eq!(code(&answer), (409, "session_cleanup_pending"));
                    Some(None)
                }
            }
        })
        .await;
        // Several rounds of the queue worker, during which it stays listed.
        let asked = docker.calls().len();
        wait_for_async("awman asks again and again", PATIENCE, || async {
            (docker.calls().len() > asked + 10).then_some(())
        })
        .await;
        let launched = w.host.runs().len();
        assert_eq!(launched, epoch as usize - 1, "two owners' containers");

        forget(docker);
        removable(docker);
        docker.on(&["rm"]);
        command = match pending {
            Some(command) => command,
            None => {
                wait_for_async("the session is free", PATIENCE, || async {
                    let (status, answer) = w.submit(&id, Some(epoch)).await;
                    (status == 202).then(|| answer["id"].as_str().unwrap().to_owned())
                })
                .await
            }
        };
        w.agent(&command).await;
    }
    docker.release();
    assert_eq!(w.ended(&command).await["status"], "done");
    w.finish().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_session_answers_while_the_runtime_hangs() {
    let w = World::start(
        "daemon::session_leases::a_session_answers_while_the_runtime_hangs",
        held,
    )
    .await;
    let docker = &w.host.docker;
    let id = w.ready(Some(1)).await;
    let command = w.run(&id, 1).await;
    w.agent(&command).await;
    for call in ["ps", "stop", "rm", "kill"] {
        docker.on(&[call]).hold_until_released();
    }
    docker.on(&["ps", "-a"]).hold_until_released();
    let asked = Instant::now();
    let (status, released) = w.release(&id, 1).await;
    assert_eq!((status, &released["stopping"]), (200, &json!([command])));
    assert_eq!(w.claim(&id, lease(2, LONG)).await.0, 200);
    assert!(asked.elapsed() < Duration::from_secs(5), "it waited for it");
    let pending = (409, "session_cleanup_pending");
    // Until then a command is accepted and waits, so none is sent to find out.
    let store = w.host.api().api.worker.as_ref().unwrap().store.clone();
    let cleanups = CommandCleanupStore::new(store);
    wait_for_async("the stop is not confirmed", PATIENCE, || async {
        let rows = cleanups.list().unwrap();
        rows.iter().any(|row| row.stuck).then_some(())
    })
    .await;
    assert_eq!(code(&w.submit(&id, Some(2)).await), pending);
    let retried = prompt(&id, Some(2));
    let refused = w.submit_with_key("refused-for-now", &retried).await;
    assert_eq!(code(&refused), pending);
    assert_eq!(w.host.runs().len(), 1);
    for call in ["stop", "rm", "kill"] {
        docker.on(&[call]);
    }
    docker.on(&["ps"]);
    docker.on(&["ps", "-a"]);
    docker.release();
    w.assert_cancelled(&command, "lease_released").await;
    // The refusal passed, so the same key does not repeat it.
    let next = wait_for_async("the same request is accepted", PATIENCE, || async {
        let (status, answer) = w.submit_with_key("refused-for-now", &retried).await;
        (status == 202).then(|| answer["id"].as_str().unwrap().to_owned())
    })
    .await;
    // A shutdown cancels a command that runs, but does not wait for the
    // runtime call that it is in.
    assert_eq!(w.ended(&next).await["status"], "done");
    w.finish().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_restart_continues_a_live_lease_and_ends_one_that_expired_meanwhile() {
    let mut w = World::start(
        "daemon::session_leases::a_restart_continues_a_live_lease_and_ends_one_that_expired_meanwhile",
        |_| {},
    )
    .await;
    let live = w.ready(Some(4)).await;
    let late = w.ready(Some(4)).await;
    let cut = w.ready(Some(4)).await;
    let before = w.session(&live).await["lease"].clone();
    w.stop().await;
    let past = chrono::Utc::now() - chrono::Duration::seconds(1);
    let leases = w.leases();
    assert!(leases.renew_owner_lease(&late, 4, 2000, past).unwrap());
    drop(leases);
    // A command whose lease ended just before awman died, with nothing stopped.
    let store = w.store();
    let command = CommandId::new();
    let terms = CommandTerms {
        lease_epoch: Some(4),
        on_restart: Some(OnRestart::Rerun),
        ..Default::default()
    };
    let (log, none) = (w.host.s.root().join("log"), Default::default());
    let args = r#"["--agent","claude","say hello"]"#;
    let (id, log) = (command.as_str(), log.to_str().unwrap());
    store
        .enqueue_command_with_terms(
            id,
            &cut,
            "exec prompt",
            args,
            log,
            &none,
            &Default::default(),
            terms,
        )
        .unwrap();
    assert!(store.claim_next_command("worker-dead").unwrap().is_some());
    let (state, reason) = (OwnerLeaseState::Released, CancelReason::LeaseReleased);
    let ended = w.leases().end_owner_lease(&cut, 4, state, reason).unwrap();
    assert_eq!(ended.unwrap().stopping(), std::slice::from_ref(&command));
    drop(store);
    w.boot().await;
    w.assert_cancelled(command.as_str(), "lease_released").await;
    assert_eq!(w.launches(command.as_str()).len(), 0);

    assert_eq!(w.session(&live).await["lease"], before);
    let command = w.run(&live, 4).await;
    assert_eq!(w.ended(&command).await["status"], "done");
    assert_eq!(w.claim(&live, lease(4, LONG)).await.0, 200);

    assert_eq!(w.session(&late).await["lease"]["state"], "expired");
    let lost = (409, "lease_lost");
    assert_eq!(code(&w.submit(&late, Some(4)).await), lost);
    assert_eq!(code(&w.claim(&late, lease(4, LONG)).await), lost);
    assert_eq!(w.claim(&late, lease(5, LONG)).await.0, 200);
    w.finish().await;
}

async fn the_setup_of_an_ended_lease_stops(id: &'static str, expires: bool) {
    let w = World::start(id, |docker| {
        docker.on(&["build"]).hold_until_released();
    })
    .await;
    let id = w.create(json!({"lease": lease(1, LONG)})).await;
    wait_for_async("its setup runs", PATIENCE, || async {
        let calls = w.host.docker.calls();
        calls.iter().any(|call| call.held).then_some(())
    })
    .await;
    if expires {
        assert_eq!(w.claim(&id, lease(1, 2000)).await.0, 200);
    } else {
        assert_eq!(w.release(&id, 1).await.0, 200);
    }
    let ended = w
        .session_until(&id, "its setup ended", |s| s["setup_status"] == "failed")
        .await;
    let state = if expires { "expired" } else { "released" };
    assert_eq!(ended["lease"]["state"], state);
    assert_eq!(w.host.runs().len(), 0);
    w.host.docker.release();
    w.finish().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_end_of_a_lease_stops_the_setup_of_its_session() {
    let id = "daemon::session_leases::the_end_of_a_lease_stops_the_setup_of_its_session";
    the_setup_of_an_ended_lease_stops(id, false).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_lease_that_expires_stops_the_setup_of_its_session() {
    let id = "daemon::session_leases::a_lease_that_expires_stops_the_setup_of_its_session";
    the_setup_of_an_ended_lease_stops(id, true).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_workflow_whose_lease_ended_does_not_tear_down_in_the_next_owners_workspace() {
    let w = World::start(
        "daemon::session_leases::a_workflow_whose_lease_ended_does_not_tear_down_in_the_next_owners_workspace",
        |docker| {
            held(docker);
            docker.on(&["run", "-d"]).stdout("feedfacefeedface\n");
        },
    )
    .await;
    let workflow = "[[steps]]\nname = \"only\"\nprompt = \"work\"\n\n\
        [[teardown]]\ntype = \"run_shell\"\ncommand = \"echo late-teardown\"\n";
    std::fs::write(w.host.seed.join("kept.toml"), workflow).unwrap();
    let docker = &w.host.docker;
    let id = w.ready(Some(1)).await;
    let mut body = prompt(&id, Some(1));
    body["subcommand"] = json!("exec workflow");
    body["args"] = json!(["kept.toml", "--agent", "claude"]);
    let (status, created) = w.ask("POST", COMMANDS, Some(body)).await;
    assert_eq!(status, 202, "{created}");
    let command = created["id"].as_str().unwrap();
    let run = w.agent(command).await;
    list(docker, &run);
    removable(docker);
    assert_eq!(w.claim(&id, lease(2, LONG)).await.0, 200);
    w.assert_cancelled(command, "lease_lost").await;
    forget(docker);
    docker.on(&["run"]).stdout("agent finished\n");
    let next = w.run(&id, 2).await;
    assert_eq!(w.ended(&next).await["status"], "done");
    let late = |call: &Call| call.argv.iter().any(|arg| arg.contains("late-teardown"));
    assert!(!docker.calls().iter().any(late), "it tore down");
    w.finish().await;
}

/// Leases are for the daemon's own user. A web page that this user opened, or a
/// proxy in front of the socket, also gets there as that user.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_request_that_somebody_passed_on_can_use_no_lease() {
    let w = World::start(
        "daemon::session_leases::a_request_that_somebody_passed_on_can_use_no_lease",
        |_| {},
    )
    .await;
    let id = w.ready(Some(1)).await;
    let path = format!("{SESSIONS}/{id}");
    let runs = json!({"session": w.body(json!({"lease": lease(1, LONG)})),
        "command": {"subcommand": "exec prompt", "args": ["hi"], "lease_epoch": 1}});
    let base = &w.owner.as_ref().unwrap().base;
    let page = Some("https://page.example");
    for (method, path, body) in [
        ("PUT", format!("{path}/lease"), Some(lease(2, LONG))),
        (
            "POST",
            SESSIONS.into(),
            Some(w.body(json!({"lease": lease(1, LONG)}))),
        ),
        ("POST", "/v1/worker/runs".into(), Some(runs)),
        ("POST", COMMANDS.into(), Some(prompt(&id, Some(1)))),
        ("DELETE", format!("{path}?epoch=1"), None),
    ] {
        let api = w.host.api();
        let answer = api
            .request_at(base, method, &path, None, page, body.clone())
            .await;
        assert_eq!(code(&answer).0, 403, "{method} {path}: {}", answer.1);
        // Not because of what it asks for.
        if method == "DELETE" {
            assert_eq!(w.ask(method, &path, body).await.0, 200);
        }
    }
    w.finish().await;
}

/// Two owners that both believe to be the next one.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn of_two_owners_with_the_same_epoch_one_gets_the_session() {
    let w = World::start(
        "daemon::session_leases::of_two_owners_with_the_same_epoch_one_gets_the_session",
        |_| {},
    )
    .await;
    let id = w.ready(None).await;
    let client = reqwest::Client::builder().no_proxy().build().unwrap();
    let url = format!("{}{SESSIONS}/{id}/lease", w.owner.as_ref().unwrap().base);
    for epoch in 1..=20u64 {
        let both = Arc::new(tokio::sync::Barrier::new(2));
        let claims = ["one", "two"].map(|owner| {
            let (both, request) = (both.clone(), client.put(&url));
            let request = request.json(&json!({"owner": owner, "epoch": epoch, "ttl_ms": LONG}));
            tokio::spawn(async move {
                both.wait().await;
                let answer = request.send().await.unwrap();
                let status = answer.status().as_u16();
                (owner, (status, answer.json::<Value>().await.unwrap()))
            })
        });
        let mut won = Vec::new();
        for claim in claims {
            let (owner, answer) = claim.await.unwrap();
            match code(&answer) {
                (200, _) => won.push(owner),
                refused => assert_eq!(refused, (409, "lease_lost")),
            }
        }
        assert_eq!(won.len(), 1, "epoch {epoch}: {won:?}");
        let seen = w.session(&id).await["lease"].clone();
        assert_eq!(
            (&seen["owner"], &seen["epoch"]),
            (&json!(won[0]), &json!(epoch))
        );
    }
    w.finish().await;
}

/// The lease has expired, but that is not written yet when its next command is
/// claimed.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_command_claimed_after_its_lease_expired_says_so() {
    let w = World::start(
        "daemon::session_leases::a_command_claimed_after_its_lease_expired_says_so",
        held,
    )
    .await;
    let docker = &w.host.docker;
    let id = w.ready(Some(1)).await;
    let command = w.run(&id, 1).await;
    w.agent(&command).await;
    let queued = w.run(&id, 1).await;
    let sql = |statement: &str| {
        let env = crate::support::env_snapshot(&w.host.s);
        let paths = ApiPaths::from_env(&env).unwrap();
        let store = SqliteSessionStore::open_from_paths(&paths).unwrap();
        store
            .with_conn(|conn| Ok(conn.execute_batch(statement)?))
            .unwrap();
    };
    sql(
        "CREATE TRIGGER refuse BEFORE UPDATE OF state ON worker_leases \
         BEGIN SELECT RAISE(ABORT, 'refused'); END",
    );
    docker.on(&["stop"]).touch(&docker.dir().join("release"));
    removable(docker);
    assert_eq!(w.claim(&id, lease(1, 2000)).await.0, 200);
    w.assert_cancelled(&command, "lease_expired").await;
    w.assert_cancelled(&queued, "lease_expired").await;
    assert_eq!(w.launches(&queued).len(), 0);
    sql("DROP TRIGGER refuse");
    w.finish().await;
}

/// A cancelled workflow whose teardown waited until its agent was gone.
struct Owed {
    w: World,
    id: String,
    command: String,
}

const OWED: &str = "echo owed-teardown";

/// Cancelled under epoch 1, beside an agent that can't be stopped.
async fn owed_teardown(id: &'static str) -> Owed {
    let w = World::start(id, |docker| {
        held(docker);
        docker.on(&["run", "-d"]).stdout("feedfacefeedface\n");
    })
    .await;
    let workflow = format!(
        "[[steps]]\nname = \"only\"\nprompt = \"work\"\n\n\
         [[teardown]]\ntype = \"run_shell\"\ncommand = \"{OWED}\"\n"
    );
    std::fs::write(w.host.seed.join("kept.toml"), workflow).unwrap();
    let docker = &w.host.docker;
    let id = w.ready(Some(1)).await;
    let mut body = prompt(&id, Some(1));
    body["subcommand"] = json!("exec workflow");
    body["args"] = json!(["kept.toml", "--agent", "claude"]);
    let (status, created) = w.ask("POST", COMMANDS, Some(body)).await;
    assert_eq!(status, 202, "{created}");
    let command = created["id"].as_str().unwrap().to_owned();
    let run = w.agent(&command).await;
    list(docker, &run);
    for stop in ["stop", "rm"] {
        docker
            .on(&[stop])
            .stderr("permission denied\n")
            .exit(1)
            .touch(&docker.dir().join("release"));
    }
    let cancel = format!("{COMMANDS}/{command}/cancel");
    assert_eq!(w.ask("POST", &cancel, None).await.0, 202);
    let ended = w.ended(&command).await;
    assert_eq!(
        (&ended["status"], &ended["cleanup_status"]),
        (&json!("cancelled"), &json!("pending")),
        "{ended}"
    );
    Owed { w, id, command }
}

fn owed_steps(docker: &FakeCli) -> usize {
    let calls = docker.calls();
    let owed = |call: &&Call| call.argv.iter().any(|arg| arg.contains(OWED));
    calls.iter().filter(owed).count()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_owed_teardown_does_not_run_after_its_lease_ended() {
    let owed = owed_teardown(
        "daemon::session_leases::an_owed_teardown_does_not_run_after_its_lease_ended",
    )
    .await;
    let (w, docker) = (&owed.w, &owed.w.host.docker);
    assert_eq!(w.release(&owed.id, 1).await.0, 200);
    assert_eq!(w.claim(&owed.id, lease(2, LONG)).await.0, 200);
    for stop in ["stop", "rm"] {
        docker.on(&[stop]);
    }
    docker.on(&["ps", "-a"]);
    docker.on(&["run"]).stdout("agent finished\n");
    let next = wait_for_async("the session is free", PATIENCE, || async {
        let (status, answer) = w.submit(&owed.id, Some(2)).await;
        (status == 202).then(|| answer["id"].as_str().unwrap().to_owned())
    })
    .await;
    assert_eq!(w.ended(&next).await["status"], "done");
    assert_eq!(owed_steps(docker), 0, "it tore down");
    owed.w.finish().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_owed_teardown_stops_when_its_lease_expires() {
    let owed =
        owed_teardown("daemon::session_leases::an_owed_teardown_stops_when_its_lease_expires")
            .await;
    let (w, docker) = (&owed.w, &owed.w.host.docker);
    // The stops that failed until now released whatever was held. The last of
    // them ends before the teardown is held, and that starts only once its
    // agent is not listed any more.
    docker.on(&["stop"]);
    docker.on(&["rm"]);
    wait_for_async("the earlier stops ended", PATIENCE, || async {
        let stop = |call: &&Call| matches!(call.argv[0].as_str(), "stop" | "rm");
        let calls = docker.calls();
        let ended = calls.iter().filter(stop).all(|call| call.exit.is_some());
        ended.then_some(())
    })
    .await;
    docker.on(&["exec"]).hold_until_released();
    forget(docker);
    // Its agent is gone, so the teardown runs, under a lease that is live.
    let prefix = command_container_prefix(&owed.command);
    let phase = wait_for_async("the teardown runs", PATIENCE, || async {
        let calls = docker.calls();
        let own = |call: &&Call| {
            call.argv[0] == "run"
                && call.argv.contains(&"-d".to_owned())
                && call.argv.iter().any(|arg| arg.starts_with(&prefix))
        };
        let waits = owed_steps(docker) == 1;
        calls.iter().find(own).filter(|_| waits).cloned()
    })
    .await;
    list(docker, &phase);
    removable(docker);
    assert_eq!(w.claim(&owed.id, lease(1, 2000)).await.0, 200);
    let renewed = Instant::now();
    wait_for_async("its container is killed", PATIENCE, || async {
        (removals(docker, &phase) > 0).then_some(())
    })
    .await;
    let gone = renewed.elapsed();
    assert!(gone < Duration::from_secs(4), "after {gone:?}");
    // Nothing is listed any more. What the removal released stays released:
    // the teardown may not have seen it yet.
    docker.on(&["ps", "-a"]);
    assert_eq!(w.claim(&owed.id, lease(2, LONG)).await.0, 200);
    docker.on(&["run"]).stdout("agent finished\n");
    let next = wait_for_async("the session is free", PATIENCE, || async {
        let (status, answer) = w.submit(&owed.id, Some(2)).await;
        (status == 202).then(|| answer["id"].as_str().unwrap().to_owned())
    })
    .await;
    assert_eq!(w.ended(&next).await["status"], "done");
    owed.w.finish().await;
}
