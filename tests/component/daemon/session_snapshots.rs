//! Workspace snapshots of sessions over the daemon's API: creating a session
//! with them, taking one, and starting another session from it.
#![cfg(unix)]
mod journeys;
mod leases;
mod methods;
mod scale;

use super::lease_exec::{Host, Options};
use super::session_git_auth::{assert_not_persisted, git_auth, sandbox, start, with_helper, TOKEN};
use super::support::{Api, Served};
use awman::command::daemon_api::keys;
use awman::data::fs::data_paths::DataPaths;
use awman::data::workspace_snapshot::{SnapshotId, SnapshotKey};
use awman::engine::git::snapshot_methods::SnapshotMethods;
use awman::frontend::api::ApiFrontendFactory;
use awman_test_support::fakes::{FakeCli, FakeGitHttp, GitHttpFault};
use awman_test_support::wait_for_async;
use serde_json::{json, Value};
use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

const SESSIONS: &str = "/v1/worker/sessions";
const RELEASE: &str = "/v1/worker/snapshots/release";

fn id_of(key: &str, epoch: u64) -> String {
    let id = SnapshotId::new(SnapshotKey::new(key), epoch, 1, &"a".repeat(40)).unwrap();
    id.to_string()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_session_names_its_snapshots_when_it_is_created() {
    let s = sandbox("daemon::session_snapshots::a_session_names_its_snapshots_when_it_is_created");
    let server = start(&s).await;
    let owner = server.serve_owner_on_private_address(&s).await;
    let create = |body: Value| {
        let mut full = json!({"session_type": "remote", "branch": "work/42",
            "repo_url": "http://127.0.0.1:9/r.git"});
        super::support::merge(&mut full, body);
        server.request_at(&owner.base, "POST", SESSIONS, None, None, Some(full))
    };
    let from = id_of("thread-42", 3);
    for (body, code) in [
        (json!({"snapshots": {"key": ""}}), "snapshot_invalid"),
        (
            json!({"snapshots": {"key": "k".repeat(201)}}),
            "snapshot_invalid",
        ),
        (
            json!({"snapshots": {"key": "k", "from": "x"}}),
            "snapshot_invalid",
        ),
        (
            json!({"snapshots": {"key": "k", "from": from}, "base_ref": "main"}),
            "snapshot_invalid",
        ),
        (
            json!({"snapshots": {"key": "k", "from": from}, "merge_refs": ["x"]}),
            "snapshot_invalid",
        ),
        (
            json!({"session_type": "local", "snapshots": {"key": "k"}}),
            "session_field_remote_only",
        ),
    ] {
        let (status, answer) = create(body.clone()).await;
        assert_eq!((status, &answer["code"]), (400, &json!(code)), "{body}");
    }
    let foreign = from.replace("git-refs.1", "s3.1");
    let (status, answer) = create(json!({"snapshots": {"key": "k", "from": foreign}})).await;
    let code = &answer["code"];
    assert_eq!((status, code), (409, &json!("snapshot_method_unavailable")));

    // The record shows it as it was sent. 200 characters are allowed.
    for sent in [
        json!({"key": "ä".repeat(200)}),
        json!({"key": "thread-42", "from": from}),
    ] {
        let (status, created) = create(json!({"snapshots": sent})).await;
        assert_eq!(status, 201, "{created}");
        assert_eq!(created["snapshots"], sent);
        let path = format!("{SESSIONS}/{}", created["id"].as_str().unwrap());
        let (_, record) = server
            .request_at(&owner.base, "GET", &path, None, None, None)
            .await;
        assert_eq!(record["snapshots"], sent);
    }
    let (_, plain) = create(json!({})).await;
    assert_eq!(plain.get("snapshots"), None);

    // Only for the local owner, even with a key that may create sessions.
    let key = keys::keys_create(&server.api, "worker").unwrap().key;
    s.redact(&key);
    let body = json!({"session_type": "remote", "repo_url": "http://127.0.0.1:9/r.git",
        "snapshots": {"key": "k"}});
    let (status, answer) = server
        .request_at(&server.base, "POST", SESSIONS, Some(&key), None, Some(body))
        .await;
    assert_eq!((status, &answer["code"]), (403, &json!("forbidden")));
    owner.stop().await;
    server.shutdown().await;
}

/// A daemon that makes sessions ready, its owner's listener, and the seed
/// repository, which it reaches over HTTP.
struct World {
    host: Host,
    owner: Option<Served>,
    /// What the daemon has besides `git-refs` from its next restart on.
    methods: SnapshotMethods,
}

impl World {
    async fn start(id: &'static str) -> Self {
        let options = Options {
            pull: false,
            push_sessions: true,
            ..Options::default()
        };
        Self::with_agent(id, options, |_| {}).await
    }

    async fn with_agent(id: &'static str, options: Options, agent: impl FnOnce(&FakeCli)) -> Self {
        let host = Host::start(id, options, |_| {}, agent).await;
        let methods = SnapshotMethods::default();
        let mut world = Self {
            host,
            owner: None,
            methods,
        };
        world.remote(&["config", "http.receivepack", "true"]);
        world.listen().await;
        world
    }

    async fn listen(&mut self) {
        self.host.server = self.host.server.take().map(with_helper);
        let owner = self.host.api().serve_owner_on_private_address(&self.host.s);
        self.owner = Some(owner.await);
    }

    async fn stop(&mut self) {
        self.owner.take().unwrap().stop().await;
        self.host.stop().await;
    }

    async fn restart(&mut self) {
        self.stop().await;
        self.boot().await;
    }

    async fn boot(&mut self) {
        let (config, methods) = (self.host.config.clone(), self.methods.clone());
        let api = Api::restart_hosted(&self.host.s, config, ApiFrontendFactory, methods);
        self.host.server = Some(api.await);
        self.listen().await;
    }

    /// Go on with the daemon of another machine: this one's knows nothing of
    /// what the first one did, and neither the clones nor the data are here.
    async fn other_machine(&mut self) {
        self.stop().await;
        let env = crate::support::env_snapshot(&self.host.s);
        let data = DataPaths::from_env(&env).unwrap();
        let gone = self.host.s.root().join("first-machine");
        assert!(!gone.exists(), "a test has two machines");
        std::fs::rename(data.home(), gone).unwrap();
        self.boot().await;
    }

    async fn finish(mut self) {
        self.owner.take().unwrap().stop().await;
        self.host.finish(|_, _| {}).await;
    }

    fn git(&self, dir: &Path, args: &[&str]) -> String {
        let id = ["-c", "user.name=t", "-c", "user.email=t@awman.invalid"];
        let run = self.host.s.command("git").args(id).args(args);
        let run = run.current_dir(dir).run();
        run.assert_success();
        run.stdout_text().trim().to_owned()
    }

    fn remote_dir(&self) -> PathBuf {
        self.host.s.root().join("remotes/origin.git")
    }

    fn remote(&self, args: &[&str]) -> String {
        self.git(&self.remote_dir(), args)
    }

    /// The IDs of all snapshots on the remote, oldest first.
    fn stored(&self) -> Vec<String> {
        let refs = self.remote(&["for-each-ref", "--format=%(refname)", "refs/awman"]);
        let mut ids: Vec<_> = refs.lines().filter_map(SnapshotId::from_ref).collect();
        ids.sort_by_key(|id| (id.epoch(), id.number()));
        ids.iter().map(ToString::to_string).collect()
    }

    async fn ask(&self, method: &str, path: &str, body: Option<Value>) -> (u16, Value) {
        let base = &self.owner.as_ref().unwrap().base;
        let api = self.host.api();
        api.request_at(base, method, path, None, None, body).await
    }

    /// A session with snapshots, once its setup is over.
    async fn session(&self, extra: Value) -> Value {
        let mut body = json!({"session_type": "remote", "branch": "work/42",
            "repo_url": self.host.url, "snapshots": {"key": "thread-42"}});
        super::support::merge(&mut body, extra);
        let (status, created) = self.ask("POST", SESSIONS, Some(body)).await;
        assert_eq!(status, 201, "{created}");
        let path = format!("{SESSIONS}/{}", created["id"].as_str().unwrap());
        wait_for_async("setup is over", Duration::from_secs(30), || async {
            let (_, session) = self.ask("GET", &path, None).await;
            let over = ["ready", "failed"].contains(&session["setup_status"].as_str().unwrap());
            over.then_some(session)
        })
        .await
    }

    async fn ready(&self, extra: Value) -> Session<'_> {
        let session = self.session(extra).await;
        assert_eq!(session["setup_status"], "ready", "{session}");
        Session {
            world: self,
            path: format!("{SESSIONS}/{}", session["id"].as_str().unwrap()),
            clone: session["workdir"].as_str().unwrap().into(),
        }
    }
}

struct Session<'a> {
    world: &'a World,
    path: String,
    clone: PathBuf,
}

impl Session<'_> {
    fn write(&self, file: &str, text: &str) {
        std::fs::write(self.clone.join(file), text).unwrap();
    }

    async fn post(&self, body: Value) -> (u16, Value) {
        let path = format!("{}/snapshots", self.path);
        self.world.ask("POST", &path, Some(body)).await
    }

    async fn get(&self, id: &str, wait_ms: u32) -> (u16, Value) {
        let path = format!("{}/snapshots/{id}?wait_ms={wait_ms}", self.path);
        self.world.ask("GET", &path, None).await
    }

    /// The state once it is final, however long that takes on this machine.
    async fn settled(&self, id: &str) -> Value {
        wait_for_async("the state is final", Duration::from_secs(30), || async {
            let (_, state) = self.get(id, 1000).await;
            (state["state"] != "pending").then_some(state)
        })
        .await
    }

    /// Take one, and wait until its state is final: its ID, whether it is a new
    /// one, and the state.
    async fn post_settled(&self, mut body: Value) -> (String, Value, Value) {
        super::support::merge(&mut body, json!({"wait": false}));
        let (status, taken) = self.post(body).await;
        assert!([200, 202].contains(&status), "{taken}");
        let id = taken["id"].as_str().unwrap().to_owned();
        let state = self.settled(&id).await;
        (id, taken["changed"].clone(), state)
    }

    /// Take one that has to be stored, and return its ID.
    async fn take(&self, epoch: u64, changed: bool) -> String {
        let (id, new, state) = self.post_settled(json!({"lease_epoch": epoch})).await;
        let expected = json!({"id": id, "state": "stored", "failure": null});
        assert_eq!((new, state), (json!(changed), expected));
        id
    }

    /// awman's private directories beside the clone.
    fn private_directories(&self) -> Vec<PathBuf> {
        let entries = std::fs::read_dir(self.clone.parent().unwrap()).unwrap();
        let entries = entries.map(|entry| entry.unwrap().path());
        let private = |path: &PathBuf| path.to_string_lossy().contains("/awman-push-");
        entries.filter(private).collect()
    }

    async fn refused(&self, body: Value) -> (u16, String) {
        let (status, answer) = self.post(body).await;
        (status, answer["code"].as_str().unwrap_or("").to_owned())
    }

    async fn close(&self) {
        let (status, closed) = self.world.ask("DELETE", &self.path, None).await;
        assert_eq!(status, 200, "{closed}");
    }
}

/// A hook on the remote that holds every push until it is let go.
struct Held(PathBuf);

impl World {
    fn hold_pushes(&self) -> Held {
        let fifo = self.host.s.root().join("hold");
        let hook = format!("[ -p '{0}' ] && read line < '{0}'; exit 0", fifo.display());
        nix::unistd::mkfifo(&fifo, nix::sys::stat::Mode::from_bits_truncate(0o600)).unwrap();
        self.hook(&hook);
        Held(fifo)
    }

    /// Let the remote decide about each push with a script.
    fn hook(&self, script: &str) {
        let hooks = self.remote_dir().join("hooks");
        std::fs::create_dir_all(&hooks).unwrap();
        let hook = hooks.join("pre-receive");
        std::fs::write(&hook, format!("#!/bin/sh\n{script}\n")).unwrap();
        std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755)).unwrap();
        self.remote(&["config", "core.hooksPath", hooks.to_str().unwrap()]);
    }
}

impl Held {
    /// Let the pushes go on, those that wait and those to come.
    fn release(self) {
        // Open for both, so that it never waits for a hook.
        let mut fifo = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&self.0)
            .unwrap();
        std::fs::remove_file(&self.0).unwrap();
        writeln!(fifo).unwrap();
        // The line is lost with the last end of the pipe.
        std::mem::forget(fifo);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_snapshot_is_stored_and_only_a_change_makes_a_new_one() {
    let mut world = World::start(
        "daemon::session_snapshots::a_snapshot_is_stored_and_only_a_change_makes_a_new_one",
    )
    .await;
    let session = world.ready(json!({})).await;
    session.write("new.txt", "new");
    let first = session.take(3, true).await;
    assert_eq!(world.stored(), std::slice::from_ref(&first));
    let known: SnapshotId = first.parse().unwrap();
    assert_eq!((known.epoch(), known.number()), (3, 1));
    // The agent's file is in it, and none that awman placed in the clone.
    let files = world.remote(&["ls-tree", "-r", "--name-only", known.commit()]);
    assert_eq!(files, "a\nnew.txt");
    assert_ne!(
        world.git(&session.clone, &["status", "--porcelain"]),
        "?? new.txt",
        "awman placed nothing, so the test shows nothing"
    );

    assert_eq!(session.take(3, false).await, first);
    // The same files, but the agent is on another commit.
    world.git(
        &session.clone,
        &["commit", "-q", "--allow-empty", "-m", "x"],
    );
    let second = session.take(4, true).await;
    session.write("new.txt", "newer");
    let third = session.take(4, true).await;
    let number = |id: &str| id.parse::<SnapshotId>().unwrap().number();
    assert_eq!((number(&second), number(&third)), (1, 2));

    // The epoch only goes up, and the state is there after a restart.
    let refused = session.refused(json!({"lease_epoch": 3})).await;
    assert_eq!(refused, (409, "lease_lost".into()));
    let (path, clone) = (session.path.clone(), session.clone.clone());
    world.restart().await;
    let session = Session {
        world: &world,
        path,
        clone,
    };
    let refused = session.refused(json!({"lease_epoch": 3})).await;
    assert_eq!(refused, (409, "lease_lost".into()));
    assert_eq!(session.take(4, false).await, third);
    let expected = json!({"id": first, "state": "stored", "failure": null});
    assert_eq!(session.get(&first, 0).await, (200, expected));

    // `stored` removes the older ones, also when nothing changed.
    let body = json!({"lease_epoch": 5, "stored": second});
    let (_, same) = session.post(body).await;
    assert_eq!(
        (&same["id"], &same["changed"]),
        (&json!(third), &json!(false))
    );
    wait_for_async("older ones are gone", Duration::from_secs(10), || async {
        (world.stored() == [second.clone(), third.clone()]).then_some(())
    })
    .await;
    wait_for_async("its session knows", Duration::from_secs(10), || async {
        (session.get(&first, 0).await.1["code"] == "snapshot_not_found").then_some(())
    })
    .await;

    // Removed by a release: the unchanged session names it no more.
    let release =
        json!({"repo_url": world.host.url, "key": "thread-42", "lease_epoch": 5, "keep": null});
    let released = world.ask("POST", RELEASE, Some(release)).await;
    assert_eq!(released, (200, json!({"removed": 2, "failed": 0})));
    let fourth = session.take(5, true).await;
    assert_eq!(world.stored(), std::slice::from_ref(&fourth));

    // One that is gone removes nothing, and the snapshot is taken all the same.
    session.write("new.txt", "newest");
    let (status, fifth) = session
        .post(json!({"lease_epoch": 5, "stored": second}))
        .await;
    assert_eq!((status, &fifth["state"]), (200, &json!("stored")));
    assert_eq!(
        world.stored(),
        [fourth, fifth["id"].as_str().unwrap().into()]
    );
    // Closing removes nothing either.
    session.close().await;
    assert_eq!(world.stored().len(), 2);
    drop(session);
    world.finish().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_pending_snapshot_is_the_only_one_that_can_be_lost() {
    let mut world = World::start(
        "daemon::session_snapshots::a_pending_snapshot_is_the_only_one_that_can_be_lost",
    )
    .await;
    let session = world.ready(json!({})).await;
    let held = world.hold_pushes();
    let take = |text: &str| {
        session.write("new.txt", text);
        session.post(json!({"lease_epoch": 1, "wait": false}))
    };
    let (status, first) = take("1").await;
    let first_id = first["id"].as_str().unwrap().to_owned();
    let expected = json!({"id": first_id, "state": "pending", "changed": true, "failure": null});
    assert_eq!((status, first), (202, expected));
    // The answer for an unchanged workspace has its state as well.
    let (status, same) = session.post(json!({"lease_epoch": 1, "wait": false})).await;
    assert_eq!(
        (status, &same["changed"], &same["id"]),
        (202, &json!(false), &json!(first_id))
    );
    let (_, second) = take("2").await;
    let second_id = second["id"].as_str().unwrap().to_owned();
    let (status, waited) = session.get(&first_id, 50).await;
    let expected = json!({"id": first_id, "state": "pending", "failure": null});
    assert_eq!((status, waited), (200, expected));

    // Nobody may rely on it, and nothing is taken or removed.
    session.write("new.txt", "3");
    let refused = session
        .refused(json!({"lease_epoch": 1, "stored": second_id}))
        .await;
    assert_eq!(refused, (409, "snapshot_pending".into()));
    let release = |keep: &str| {
        let body =
            json!({"repo_url": world.host.url, "key": "thread-42", "lease_epoch": 1, "keep": keep});
        world.ask("POST", RELEASE, Some(body))
    };
    assert_eq!(release(&second_id).await.1["code"], "snapshot_pending");

    held.release();
    let stored = session.settled(&second_id).await;
    assert_eq!(stored["state"], "stored", "{stored}");
    // In order: the first one was there before.
    assert_eq!(session.get(&first_id, 0).await.1["state"], "stored");
    assert_eq!(world.stored(), [first_id.clone(), second_id.clone()]);

    // One whose daemon stops is lost, also when its files got to the remote.
    let held = world.hold_pushes();
    let (_, lost) = session.post(json!({"lease_epoch": 1, "wait": false})).await;
    let lost = lost["id"].as_str().unwrap().to_owned();
    let (path, clone) = (session.path.clone(), session.clone.clone());
    world.restart().await;
    held.release();
    let session = Session {
        world: &world,
        path,
        clone,
    };
    let (_, state) = session.get(&lost, 0).await;
    assert_eq!(
        (&state["state"], &state["failure"]["code"]),
        (&json!("failed"), &json!("daemon_restarted"))
    );
    let refused = session
        .refused(json!({"lease_epoch": 1, "stored": lost}))
        .await;
    assert_eq!(refused, (409, "snapshot_pending".into()));
    // The same files get an ID that works.
    let again = session.take(1, true).await;
    assert_ne!(again, lost);

    // Closing the session ends one that is on its way.
    let held = world.hold_pushes();
    session.write("new.txt", "4");
    let (_, last) = session.post(json!({"lease_epoch": 1, "wait": false})).await;
    session.close().await;
    let state = session.settled(last["id"].as_str().unwrap()).await;
    assert_eq!(
        (&state["state"], &state["failure"]["code"]),
        (&json!("failed"), &json!("session_closed"))
    );
    held.release();
    let (status, code) = session.refused(json!({"lease_epoch": 1})).await;
    assert_eq!((status, &*code), (404, "session_not_found"));
    drop(session);
    world.finish().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_snapshot_that_cannot_be_taken_or_stored_says_why() {
    let world = World::start(
        "daemon::session_snapshots::a_snapshot_that_cannot_be_taken_or_stored_says_why",
    )
    .await;
    let session = world.ready(json!({})).await;
    let other = id_of("another", 1);
    // The one after it would have an ID that nobody can use.
    let highest = SnapshotId::new(
        SnapshotKey::new("thread-42"),
        1,
        (1 << 53) - 2,
        &"a".repeat(40),
    );
    let highest = highest.unwrap().to_string();
    for (body, status, code) in [
        (json!({"lease_epoch": -1}), 400, "snapshot_invalid"),
        (
            json!({"lease_epoch": 9007199254740992u64}),
            400,
            "snapshot_invalid",
        ),
        (
            json!({"lease_epoch": 1, "stored": "x"}),
            400,
            "snapshot_invalid",
        ),
        (
            json!({"lease_epoch": 1, "stored": other}),
            400,
            "snapshot_invalid",
        ),
        (
            json!({"lease_epoch": 1, "stored": highest}),
            400,
            "snapshot_invalid",
        ),
        (
            json!({"lease_epoch": 1, "stored": other.replace("git-refs", "s3")}),
            409,
            "snapshot_method_unavailable",
        ),
    ] {
        assert_eq!(
            session.refused(body.clone()).await,
            (status, code.into()),
            "{body}"
        );
    }
    let (status, answer) = session.get(&other, 0).await;
    assert_eq!(
        (status, &answer["code"]),
        (404, &json!("snapshot_not_found"))
    );
    assert_eq!(session.get(&other, 30_001).await.0, 400);

    // What a snapshot would leave out.
    std::fs::create_dir_all(session.clone.join("nested")).unwrap();
    world.git(&session.clone.join("nested"), &["init", "-q"]);
    let (status, answer) = session.post(json!({"lease_epoch": 1})).await;
    assert_eq!(
        (status, &answer["code"]),
        (409, &json!("snapshot_incomplete"))
    );
    let details = json!({"path": "nested/", "reason": "nested_repository"});
    assert_eq!(answer["details"], details);
    std::fs::rename(
        session.clone.join("nested"),
        world.host.s.root().join("nested"),
    )
    .unwrap();
    assert_eq!(world.stored(), [""; 0]);

    // Nothing is committed.
    let head = session.head();
    let branch = "refs/heads/work/42";
    world.git(&session.clone, &["update-ref", "-d", branch]);
    let refused = session.refused(json!({"lease_epoch": 1})).await;
    assert_eq!(refused, (409, "snapshot_empty_repository".into()));
    world.git(&session.clone, &["update-ref", branch, &head]);

    // The remote refuses it, and then takes the same files under a new ID.
    world.hook("exit 1");
    let (status, answer) = session.post(json!({"lease_epoch": 1})).await;
    assert_eq!((status, &answer["state"]), (200, &json!("failed")));
    assert_eq!(answer["failure"]["code"], "push_failed");
    world.hook("exit 0");
    let id = session.take(1, true).await;
    assert_ne!(json!(id), answer["id"]);

    let plain = world
        .ready(json!({"branch": "plain", "snapshots": null}))
        .await;
    let refused = plain.refused(json!({"lease_epoch": 1})).await;
    assert_eq!(refused, (409, "snapshots_not_enabled".into()));
    assert_eq!(plain.get(&id, 0).await.1["code"], "snapshots_not_enabled");

    // Only for the local owner.
    let api = world.host.api();
    for (method, path) in [
        ("POST", format!("{}/snapshots", session.path)),
        ("GET", format!("{}/snapshots/{id}", session.path)),
    ] {
        let body = (method == "POST").then(|| json!({"lease_epoch": 1}));
        let key = Some(&*world.host.key);
        let (status, answer) = api
            .request_at(&api.base, method, &path, key, None, body)
            .await;
        assert_eq!(status, 403, "{answer}");
    }
    drop((session, plain));
    world.finish().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn storing_uses_the_sessions_credentials_and_tries_again() {
    let mut world = World::start(
        "daemon::session_snapshots::storing_uses_the_sessions_credentials_and_tries_again",
    )
    .await;
    let dropped = Arc::new(AtomicBool::new(false));
    let once = dropped.clone();
    let http = FakeGitHttp::builder(&world.host.s, &world.host.s.root().join("remotes"))
        .basic_auth("alice", TOKEN)
        .fault(move |request| {
            (request.is_push_rpc() && !once.swap(true, Ordering::SeqCst))
                .then_some(GitHttpFault::ApplyThenDrop)
        })
        .start();
    let auth = git_auth(TOKEN);
    let private = json!({"repo_url": http.url("origin.git"), "git_auth": auth});
    let session = world.ready(private).await;
    session.write("new.txt", "1");
    let first = session.take(1, true).await;
    assert!(dropped.load(Ordering::SeqCst), "nothing was tried again");

    // A restart loses them, and a request can bring them again for itself.
    let (path, clone) = (session.path.clone(), session.clone.clone());
    world.restart().await;
    let session = Session {
        world: &world,
        path,
        clone,
    };
    session.write("new.txt", "2");
    let refused = session.refused(json!({"lease_epoch": 1})).await;
    assert_eq!(refused, (409, "credentials_lost".into()));
    let (_, _, taken) = session
        .post_settled(json!({"lease_epoch": 1, "git_auth": auth}))
        .await;
    assert_eq!(taken["state"], "stored", "{taken}");
    assert_eq!(world.stored().len(), 2);
    let refused = session.refused(json!({"lease_epoch": 1})).await;
    assert_eq!(refused, (409, "credentials_lost".into()));
    // Ones that the remote refuses.
    session.write("new.txt", "3");
    let wrong = "test-secret-snapshot-wrong";
    world.host.s.redact(wrong);
    let (_, _, failed) = session
        .post_settled(json!({"lease_epoch": 1, "git_auth": git_auth(wrong)}))
        .await;
    assert_eq!(failed["failure"]["code"], "git_auth_failed", "{failed}");
    assert_eq!(session.get(&first, 0).await.1["state"], "stored");
    drop(session);
    let root = world.host.s.root().to_path_buf();
    world.stop().await;
    assert_not_persisted(&root, TOKEN);
    drop(http);
    world.host.finish(|_, _| {}).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_owner_that_lost_its_epoch_stores_nothing_more() {
    let world =
        World::start("daemon::session_snapshots::an_owner_that_lost_its_epoch_stores_nothing_more")
            .await;
    let session = world.ready(json!({})).await;
    let held = world.hold_pushes();
    let mut ids = Vec::new();
    for (epoch, text) in [(1, "1"), (1, "2"), (2, "3")] {
        session.write("new.txt", text);
        let (status, taken) = session
            .post(json!({"lease_epoch": epoch, "wait": false}))
            .await;
        assert_eq!(status, 202, "{taken}");
        ids.push(taken["id"].as_str().unwrap().to_owned());
    }
    held.release();
    // The first push had begun. The second one's owner was gone by then.
    let last = session.settled(&ids[2]).await;
    assert_eq!(last["state"], "stored");
    let (_, second) = session.get(&ids[1], 0).await;
    assert_eq!(
        (&second["state"], &second["failure"]["code"]),
        (&json!("failed"), &json!("lease_lost"))
    );
    assert!(!world.stored().contains(&ids[1]));

    // Two at once: each is whole, and has a number of its own.
    session.write("new.txt", "4");
    let body = || json!({"lease_epoch": 2});
    let (one, two) = tokio::join!(session.post(body()), session.post(body()));
    assert_eq!(one.1["id"], two.1["id"]);
    let changed = [&one.1["changed"], &two.1["changed"]];
    assert!(changed.contains(&&json!(true)) && changed.contains(&&json!(false)));
    drop(session);
    world.finish().await;
}

impl World {
    /// A command's work, pushed by somebody: `change` in a clone of its own.
    fn push(&self, change: impl FnOnce(&Path)) -> String {
        let dir = tempfile::tempdir_in(self.host.s.root()).unwrap();
        let url = self.remote_dir();
        self.git(dir.path(), &["clone", "-q", url.to_str().unwrap(), "."]);
        let start = match self.remote(&["branch", "--list", "work/42"]).is_empty() {
            true => "HEAD",
            false => "origin/work/42",
        };
        self.git(dir.path(), &["checkout", "-q", "-B", "work/42", start]);
        change(dir.path());
        self.git(dir.path(), &["add", "-A"]);
        self.git(dir.path(), &["commit", "-q", "-m", "pushed"]);
        self.git(dir.path(), &["push", "-q", "origin", "work/42"]);
        self.git(dir.path(), &["rev-parse", "HEAD"])
    }

    /// The ref that awman makes for a commit of its own.
    fn note_own(&self, epoch: u64, number: u64, commit: &str) {
        let id = SnapshotId::new(SnapshotKey::new("thread-42"), epoch, number, commit).unwrap();
        self.remote(&["update-ref", &id.ref_name(), commit]);
    }

    async fn from(&self, id: &str) -> Session<'_> {
        let snapshots = json!({"key": "thread-42", "from": id});
        self.ready(json!({"snapshots": snapshots})).await
    }
}

impl Session<'_> {
    fn read(&self, file: &str) -> Option<String> {
        std::fs::read_to_string(self.clone.join(file)).ok()
    }

    fn head(&self) -> String {
        self.world.git(&self.clone, &["rev-parse", "HEAD"])
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_session_starts_with_the_files_of_a_snapshot() {
    let mut world =
        World::start("daemon::session_snapshots::a_session_starts_with_the_files_of_a_snapshot")
            .await;
    let session = world.ready(json!({})).await;
    session.write("committed.txt", "1");
    world.git(&session.clone, &["add", "committed.txt"]);
    world.git(&session.clone, &["commit", "-q", "-m", "the agent's"]);
    session.write("new.txt", "new");
    std::fs::remove_file(session.clone.join("a")).unwrap();
    let id = session.take(3, true).await;

    let next = world.from(&id).await;
    assert_eq!(next.head(), session.head());
    let branch = world.git(&next.clone, &["branch", "--show-current"]);
    assert_eq!(branch, "work/42");
    assert_eq!(
        (next.read("new.txt"), next.read("a")),
        (Some("new".into()), None)
    );
    // It knows the snapshot, whose epoch counts for it as well.
    assert_eq!(next.get(&id, 0).await.1["state"], "stored");
    let refused = next.refused(json!({"lease_epoch": 2})).await;
    assert_eq!(refused, (409, "lease_lost".into()));
    assert_eq!(next.take(3, false).await, id);
    next.write("new.txt", "newer");
    let second = next.take(3, true).await;
    assert_eq!(second.parse::<SnapshotId>().unwrap().number(), 2);
    // Numbers go on from the newest one, not from the one it started with.
    let again = world.from(&id).await;
    again.write("new.txt", "other");
    let third = again.take(3, true).await;
    assert_eq!(third.parse::<SnapshotId>().unwrap().number(), 3);

    // With another key it is only read.
    let fork = json!({"snapshots": {"key": "fork", "from": id}, "branch": "fork"});
    let fork = world.ready(fork).await;
    assert_eq!(fork.read("new.txt"), Some("new".into()));
    assert_eq!(fork.get(&id, 0).await.0, 404);
    let own = fork.take(1, true).await;
    assert_eq!(own.parse::<SnapshotId>().unwrap().number(), 1);

    // What is gone stops the setup, and nothing else is started instead.
    let name = id.parse::<SnapshotId>().unwrap().ref_name();
    world.remote(&["update-ref", "-d", &name]);
    let body = json!({"snapshots": {"key": "thread-42", "from": id}});
    let failed = world.session(body).await;
    assert_eq!(failed["setup_status"], "failed", "{failed}");
    assert_eq!(failed["setup_error"]["code"], "snapshot_not_found");
    assert_eq!(failed["setup_error"]["stage"], "snapshot");
    let workdir = Path::new(failed["workdir"].as_str().unwrap());
    assert!(!workdir.exists(), "the clone was left behind");
    drop((session, next, again, fork));
    world.restart().await;
    world.finish().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_moved_branch_is_merged_unless_awman_pushed_it() {
    let world =
        World::start("daemon::session_snapshots::a_moved_branch_is_merged_unless_awman_pushed_it")
            .await;
    let write = |file: &'static str, text: &'static str| {
        move |dir: &Path| std::fs::write(dir.join(file), text).unwrap()
    };
    let session = world.ready(json!({})).await;
    session.write("a", "mine");
    session.write("new.txt", "new");
    let id = session.take(1, true).await;

    // Not on the remote yet, but awman noted what it pushed there.
    let own = world.push(|dir| {
        std::fs::write(dir.join("a"), "newest").unwrap();
    });
    world.note_own(1, 2, &own);
    world.remote(&["update-ref", "-d", "refs/heads/work/42"]);
    let next = world.from(&id).await;
    assert_eq!(
        (next.head(), next.read("a")),
        (own.clone(), Some("newest".into()))
    );
    // It was deleted since, so it doesn't come back.
    assert_eq!(next.read("new.txt"), None);
    assert_eq!(
        next.take(1, true)
            .await
            .parse::<SnapshotId>()
            .unwrap()
            .number(),
        3
    );

    // The same with the branch, also if somebody else has pushed on top.
    world.remote(&["update-ref", "refs/heads/work/42", &own]);
    let theirs = world.push(write("theirs.txt", "theirs"));
    let next = world.from(&id).await;
    assert_eq!(
        (next.head(), next.read("a")),
        (theirs, Some("newest".into()))
    );
    assert_eq!(next.read("new.txt"), None);

    // Only somebody else pushed: both changes are there, theirs committed.
    for (epoch, number) in [(1, 2), (1, 3)] {
        for name in world.stored() {
            let known: SnapshotId = name.parse().unwrap();
            if (known.epoch(), known.number()) == (epoch, number) {
                world.remote(&["update-ref", "-d", &known.ref_name()]);
            }
        }
    }
    world.remote(&["update-ref", "-d", "refs/heads/work/42"]);
    let theirs = world.push(write("theirs.txt", "theirs"));
    let next = world.from(&id).await;
    assert_eq!(
        next.head(),
        theirs,
        "refs of the remote:\n{}\ncommits of the remote:\n{}\nrefs of the clone:\n{}",
        world.remote(&["for-each-ref"]),
        world.remote(&["log", "--all", "--format=%H %P %s", "-12"]),
        world.git(&next.clone, &["for-each-ref"]),
    );
    let files = ["a", "new.txt", "theirs.txt"].map(|file| next.read(file).unwrap());
    assert_eq!(files, ["mine", "new", "theirs"]);
    assert_ne!(next.take(1, true).await, id);

    // A conflict: exactly the snapshot, on the agent's own commit.
    world.push(write("a", "theirs"));
    let next = world.from(&id).await;
    assert_eq!(next.head(), session.head());
    assert_eq!(
        (next.read("a"), next.read("theirs.txt")),
        (Some("mine".into()), None)
    );
    assert_eq!(next.take(1, false).await, id);
    drop((session, next));
    world.finish().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_restart_while_a_snapshot_is_put_back_leaves_no_ready_session() {
    let mut world = World::start(
        "daemon::session_snapshots::a_restart_while_a_snapshot_is_put_back_leaves_no_ready_session",
    )
    .await;
    let session = world.ready(json!({})).await;
    session.write("new.txt", "new");
    let id = session.take(1, true).await;
    drop(session);
    // The clone gets through, and the fetch of the snapshot doesn't.
    let fetches = Arc::new(AtomicUsize::new(0));
    let seen = fetches.clone();
    let http = FakeGitHttp::builder(&world.host.s, &world.host.s.root().join("remotes"))
        .fault(move |request| {
            let fetch = request.path.ends_with("/git-upload-pack");
            // One for the refs and one for the objects of each.
            (fetch && seen.fetch_add(1, Ordering::SeqCst) >= 2)
                .then_some(GitHttpFault::StallBeforeResponse)
        })
        .start();
    let body = json!({"session_type": "remote", "branch": "work/42",
        "repo_url": http.url("origin.git"), "snapshots": {"key": "thread-42", "from": id}});
    let (status, created) = world.ask("POST", SESSIONS, Some(body)).await;
    assert_eq!(status, 201, "{created}");
    let path = format!("{SESSIONS}/{}", created["id"].as_str().unwrap());
    wait_for_async("the fetch stalls", Duration::from_secs(20), || async {
        (fetches.load(Ordering::SeqCst) > 2).then_some(())
    })
    .await;
    world.restart().await;
    let (_, after) = world.ask("GET", &path, None).await;
    assert_ne!(after["setup_status"], "ready", "{after}");
    let (status, _) = world
        .ask(
            "POST",
            &format!("{path}/snapshots"),
            Some(json!({"lease_epoch": 1})),
        )
        .await;
    assert_ne!(status, 200);
    drop(http);
    world.finish().await;
}

impl Session<'_> {
    /// Run a command whose agent did what the test has done in the clone.
    async fn command(&self) -> Value {
        let id = self.path.rsplit('/').next().unwrap();
        let body = json!({"session_id": id, "subcommand": "exec prompt",
            "args": ["--agent", "claude", "go"]});
        let (status, created) = self
            .world
            .ask("POST", "/v1/worker/commands", Some(body))
            .await;
        assert!((200..300).contains(&status), "{created}");
        let path = format!("/v1/worker/commands/{}", created["id"].as_str().unwrap());
        let ended = wait_for_async("the command ends", Duration::from_secs(30), || async {
            let (_, command) = self.world.ask("GET", &path, None).await;
            let ended = ["done", "error", "cancelled"].contains(&command["status"].as_str()?);
            ended.then_some(command)
        })
        .await;
        assert_eq!(ended["status"], "done", "{ended}");
        ended
    }
}

impl World {
    /// Commit what awman places in a clone, so that a command which changes
    /// nothing has nothing to push.
    async fn keep_placed_files(&self) {
        let session = self.ready(json!({"branch": "placed"})).await;
        self.git(&session.clone, &["add", "-A"]);
        self.git(&session.clone, &["commit", "-q", "-m", "placed"]);
        let url = self.remote_dir();
        self.git(
            &session.clone,
            &["push", "-q", url.to_str().unwrap(), "HEAD:main"],
        );
    }

    /// The refs that note awman's own pushes, by their commits.
    fn noted(&self) -> Vec<SnapshotId> {
        let ids = self.stored();
        let ids = ids.iter().map(|id| id.parse::<SnapshotId>().unwrap());
        ids.filter(|id| {
            let subject = self.remote(&["log", "-1", "--format=%s", id.commit()]);
            subject != "awman workspace snapshot"
        })
        .collect()
    }

    fn branch(&self) -> String {
        self.remote(&["rev-parse", "refs/heads/work/42"])
    }

    /// Earlier ones go in the background.
    async fn one_noted(&self, commit: &str) {
        wait_for_async("one push is noted", Duration::from_secs(10), || async {
            let noted = self.noted();
            (noted.len() == 1 && noted[0].commit() == commit).then_some(())
        })
        .await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_pushed_turn_is_newer_than_the_snapshot_before_it() {
    let world = World::start(
        "daemon::session_snapshots::a_pushed_turn_is_newer_than_the_snapshot_before_it",
    )
    .await;
    // Nothing is noted for a session that has never had a snapshot.
    let session = world.ready(json!({"push": true})).await;
    session.write("first.txt", "1");
    session.command().await;
    assert_eq!(world.stored(), [""; 0]);

    // Both turns change a file, and the second one deletes one of the first.
    session.write("a", "turn 1");
    session.write("new.txt", "turn 1");
    let first = session.take(1, true).await;
    session.write("a", "turn 2");
    std::fs::remove_file(session.clone.join("new.txt")).unwrap();
    session.command().await;
    assert_eq!(world.noted().len(), 1);
    assert_eq!(world.noted()[0].commit(), world.branch());
    let next = world.from(&first).await;
    assert_eq!(
        (next.head(), next.read("a")),
        (world.branch(), Some("turn 2".into()))
    );
    assert_eq!(next.read("new.txt"), None);
    let status = world.git(&next.clone, &["status", "--porcelain", "a", "new.txt"]);
    assert_eq!(status, "");

    // Nothing changed since the push, and still it has an ID of its own.
    let second = session.take(1, true).await;
    assert_eq!(session.take(1, false).await, second);
    // The next push from there is no conflict.
    let next = world
        .ready(json!({"push": true, "snapshots": {"key": "thread-42", "from": second}}))
        .await;
    next.write("a", "turn 3");
    next.command().await;
    assert_eq!(world.remote(&["show", "work/42:a"]), "turn 3");
    world.one_noted(&world.branch()).await;

    // A turn that undoes what a snapshot holds has nothing to push.
    next.write("again.txt", "same");
    let third = next.take(1, true).await;
    std::fs::remove_file(next.clone.join("again.txt")).unwrap();
    let before = world.branch();
    next.command().await;
    assert_eq!(world.branch(), before);
    world.one_noted(&before).await;
    let last = world.from(&third).await;
    assert_eq!(last.read("again.txt"), None);
    // The same change once more is a new one.
    next.write("again.txt", "same");
    assert_ne!(next.take(1, true).await, third);

    let release =
        json!({"repo_url": world.host.url, "key": "thread-42", "lease_epoch": 1, "keep": null});
    let (_, released) = world.ask("POST", RELEASE, Some(release)).await;
    assert_eq!(released, json!({"removed": 5, "failed": 0}));
    assert_eq!(world.stored(), [""; 0]);
    drop((session, next, last));
    world.finish().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_push_is_noted_before_the_branch_is_on_the_remote() {
    let world = World::start(
        "daemon::session_snapshots::a_push_is_noted_before_the_branch_is_on_the_remote",
    )
    .await;
    world.keep_placed_files().await;
    let session = world.ready(json!({"push": true})).await;
    session.write("undone.txt", "1");
    let id = session.take(1, true).await;
    std::fs::remove_file(session.clone.join("undone.txt")).unwrap();
    session.command().await;
    assert_eq!(world.remote(&["branch", "--list", "work/42"]), "");
    world.one_noted(&session.head()).await;
    let next = world.from(&id).await;
    assert_eq!(next.read("undone.txt"), None);
    drop((session, next));
    world.finish().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_remote_that_takes_less_still_gets_the_branch() {
    let world =
        World::start("daemon::session_snapshots::a_remote_that_takes_less_still_gets_the_branch")
            .await;
    let lost = Arc::new(AtomicBool::new(false));
    let once = lost.clone();
    let http = FakeGitHttp::builder(&world.host.s, &world.host.s.root().join("remotes"))
        .fault(move |request| {
            (request.is_push_rpc() && once.swap(false, Ordering::SeqCst))
                .then_some(GitHttpFault::ApplyThenDrop)
        })
        .start();
    let session = world
        .ready(json!({"push": true, "repo_url": http.url("origin.git")}))
        .await;
    session.write("a", "0");
    session.take(1, true).await;

    // The remote pushed both, and its answer got lost.
    lost.store(true, Ordering::SeqCst);
    session.write("a", "1");
    session.command().await;
    assert!(!lost.load(Ordering::SeqCst), "nothing was lost");
    assert_eq!(world.remote(&["show", "work/42:a"]), "1");
    world.one_noted(&world.branch()).await;

    world.remote(&["config", "receive.advertiseAtomic", "false"]);
    session.write("a", "2");
    session.command().await;
    assert_eq!(world.remote(&["show", "work/42:a"]), "2");
    world.one_noted(&world.branch()).await;

    // Now it refuses the hidden ref, with and without atomic pushes.
    world.remote(&["config", "receive.hideRefs", "refs/awman"]);
    for (atomic, text) in [("false", "3"), ("true", "4")] {
        world.remote(&["config", "receive.advertiseAtomic", atomic]);
        session.write("a", text);
        session.command().await;
        assert_eq!(world.remote(&["show", "work/42:a"]), text);
        assert_ne!(world.noted()[0].commit(), world.branch());
    }
    drop(session);
    drop(http);
    world.finish().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_snapshot_during_a_command_changes_nothing_that_the_agent_sees() {
    let id = "daemon::session_snapshots::a_snapshot_during_a_command_changes_nothing_that_the_agent_sees";
    let options = Options {
        pull: false,
        push_sessions: true,
        ..Options::default()
    };
    let world = World::with_agent(id, options, |docker| {
        docker.on(&["run"]).hold_until_released();
    })
    .await;
    let session = world.ready(json!({})).await;
    session.write("staged.txt", "staged");
    world.git(&session.clone, &["add", "staged.txt"]);
    session.write("staged.txt", "and changed since");
    let seen = || {
        let file = |name: &str| std::fs::read(session.clone.join(".git").join(name)).unwrap();
        let git = |args: &[&str]| world.git(&session.clone, args);
        // Last, because `status` may write the index.
        let metadata = (file("HEAD"), file("index"));
        let refs = git(&["for-each-ref"]);
        (
            metadata,
            refs,
            git(&["--no-optional-locks", "status", "--porcelain"]),
        )
    };
    let before = seen();
    let command = session.command();
    let taken = async {
        wait_for_async("the agent runs", Duration::from_secs(20), || async {
            let calls = world.host.docker.calls();
            calls.iter().any(|call| call.held).then_some(())
        })
        .await;
        let first = session.take(1, true).await;
        assert_eq!(seen(), before);
        session.write("staged.txt", "a later step");
        assert_ne!(session.take(1, true).await, first);
        world.host.docker.release();
        first
    };
    let (_, first) = tokio::join!(command, taken);
    let commit = first.parse::<SnapshotId>().unwrap();
    let staged = format!("{}:staged.txt", commit.commit());
    assert_eq!(world.remote(&["show", &staged]), "and changed since");
    drop(session);
    world.finish().await;
}

impl World {
    async fn release(&self, repository: &str, epoch: u64) -> Value {
        let body = json!({"repo_url": self.host.http.url(repository), "key": "thread-42",
            "lease_epoch": epoch, "keep": null});
        let (status, released) = self.ask("POST", RELEASE, Some(body)).await;
        assert_eq!(status, 200, "{released}");
        released
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_clean_up_never_removes_the_snapshot_that_was_just_taken() {
    let world = World::start(
        "daemon::session_snapshots::a_clean_up_never_removes_the_snapshot_that_was_just_taken",
    )
    .await;
    let closed = world.ready(json!({})).await;
    closed.write("new.txt", "1");
    closed.take(12, true).await;
    closed.write("new.txt", "2");
    let kept = closed.take(12, true).await;
    closed.close().await;

    // A new session without `from` doesn't know the numbers, but its caller does.
    let session = world.ready(json!({})).await;
    session.write("new.txt", "3");
    let body = json!({"lease_epoch": 12, "stored": kept});
    let (taken, _, state) = session.post_settled(body).await;
    assert_eq!(state["state"], "stored", "{state}");
    assert_eq!(taken.parse::<SnapshotId>().unwrap().number(), 3);
    // The next one is stored after that clean-up.
    session.write("new.txt", "4");
    let next = session.take(12, true).await;
    assert_eq!(world.stored(), [kept, taken, next]);

    // The caller has kept one of a later owner.
    let commit = world.remote(&["rev-parse", "main"]);
    world.note_own(14, 1, &commit);
    let later = SnapshotId::new(SnapshotKey::new("thread-42"), 14, 1, &commit).unwrap();
    let later = later.to_string();
    session.write("new.txt", "5");
    let body = json!({"lease_epoch": 12, "stored": later});
    let (taken, _, _) = session.post_settled(body).await;
    session.write("new.txt", "6");
    let next = session.take(12, true).await;
    assert_eq!(world.stored(), [taken, next, later]);
    drop((closed, session));
    world.finish().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_session_knows_exactly_which_of_its_snapshots_are_gone() {
    let world = World::start(
        "daemon::session_snapshots::a_session_knows_exactly_which_of_its_snapshots_are_gone",
    )
    .await;
    let session = world.ready(json!({})).await;
    session.write("new.txt", "1");
    let first = session.take(1, true).await;
    session.write("new.txt", "2");
    let second = session.take(1, true).await;
    let released = world.release("origin.git", 1).await;
    assert_eq!(released, json!({"removed": 2, "failed": 0}));

    // The clean-up doesn't find what the caller names, and removes nothing.
    session.write("new.txt", "3");
    let body = json!({"lease_epoch": 1, "stored": second});
    let (third, _, _) = session.post_settled(body).await;
    session.write("new.txt", "4");
    let last = session.take(1, true).await;
    for gone in [&first, &second] {
        assert_eq!(session.get(gone, 0).await.1["code"], "snapshot_not_found");
    }

    // The same key, and even the same snapshots, in another repository.
    let other = world.host.s.root().join("remotes/other.git");
    world.remote(&["clone", "-q", "--mirror", ".", other.to_str().unwrap()]);
    world.git(&other, &["config", "http.receivepack", "true"]);
    let released = world.release("other.git", 1).await;
    assert_eq!(released, json!({"removed": 2, "failed": 0}));
    assert_eq!(session.get(&third, 0).await.1["state"], "stored");
    assert_eq!(session.take(1, false).await, last);
    drop(session);
    world.finish().await;
}

/// Git waits here for as long as nobody writes to it.
fn block_listing(session: &Session<'_>) -> PathBuf {
    let fifo = session.clone.join(".gitignore");
    nix::unistd::mkfifo(&fifo, nix::sys::stat::Mode::from_bits_truncate(0o600)).unwrap();
    fifo
}

/// Let Git go on, now and later: the writer stays.
fn unblock(fifo: &Path) {
    let file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(fifo);
    std::mem::forget(file.unwrap());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_snapshot_released_while_the_next_is_taken_is_not_named_again() {
    let world = World::start(
        "daemon::session_snapshots::a_snapshot_released_while_the_next_is_taken_is_not_named_again",
    )
    .await;
    let session = world.ready(json!({})).await;
    session.write("new.txt", "1");
    let first = session.take(1, true).await;
    let fifo = block_listing(&session);
    let release = async {
        wait_for_async("the files are read", Duration::from_secs(30), || async {
            (session.private_directories().len() == 2).then_some(())
        })
        .await;
        world.release("origin.git", 1).await;
        unblock(&fifo);
    };
    let body = json!({"lease_epoch": 1, "wait": false});
    let ((_, taken), ()) = tokio::join!(session.post(body), release);
    assert_eq!(taken["changed"], true, "{taken}");
    let id = taken["id"].as_str().unwrap();
    assert_ne!(id, first);
    assert_eq!(session.settled(id).await["state"], "stored");
    assert_eq!(world.stored(), [id]);
    drop(session);
    world.finish().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn private_directories_go_with_a_restart_and_with_their_session() {
    let mut world = World::start(
        "daemon::session_snapshots::private_directories_go_with_a_restart_and_with_their_session",
    )
    .await;
    let session = world.ready(json!({})).await;
    session.take(1, true).await;
    assert_eq!(session.private_directories().len(), 1);
    let (path, clone) = (session.path.clone(), session.clone.clone());
    // A daemon that is killed leaves them.
    let left = clone.parent().unwrap().join("awman-push-left/objects");
    std::fs::create_dir_all(&left).unwrap();
    std::fs::write(left.join("x"), "x").unwrap();
    world.restart().await;
    let session = Session {
        world: &world,
        path,
        clone,
    };
    assert_eq!(session.private_directories(), [""; 0].map(PathBuf::from));
    session.take(1, false).await;

    std::fs::create_dir_all(&left).unwrap();
    session.close().await;
    wait_for_async("they are gone", Duration::from_secs(10), || async {
        session.private_directories().is_empty().then_some(())
    })
    .await;
    drop(session);
    world.finish().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_push_is_noted_for_the_owner_at_that_moment() {
    let id = "daemon::session_snapshots::a_push_is_noted_for_the_owner_at_that_moment";
    let options = Options {
        pull: false,
        push_sessions: true,
        ..Options::default()
    };
    let world = World::with_agent(id, options, |docker| {
        docker.on(&["run"]).hold_until_released();
    })
    .await;
    let session = world.ready(json!({"push": true})).await;
    session.write("new.txt", "1");
    session.take(1, true).await;
    session.write("new.txt", "2");
    let next_owner = async {
        wait_for_async("the agent runs", Duration::from_secs(20), || async {
            let calls = world.host.docker.calls();
            calls.iter().any(|call| call.held).then_some(())
        })
        .await;
        // The push stops where it looks for files to commit.
        let fifo = block_listing(&session);
        world.host.docker.release();
        wait_for_async("the push begins", Duration::from_secs(20), || async {
            (session.private_directories().len() == 2).then_some(())
        })
        .await;
        let seen = async {
            wait_for_async(
                "the next owner is here",
                Duration::from_secs(30),
                || async { (session.private_directories().len() == 3).then_some(()) },
            )
            .await;
            unblock(&fifo);
        };
        let body = json!({"lease_epoch": 2, "wait": false});
        let ((status, taken), ()) = tokio::join!(session.post(body), seen);
        assert_eq!(status, 202, "{taken}");
    };
    tokio::join!(session.command(), next_owner);
    world.one_noted(&world.branch()).await;
    let noted = &world.noted()[0];
    assert_eq!((noted.epoch(), noted.number()), (2, 2));
    drop(session);
    world.finish().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_note_that_fails_is_tried_once_and_changes_no_command() {
    let world = World::start(
        "daemon::session_snapshots::a_note_that_fails_is_tried_once_and_changes_no_command",
    )
    .await;
    world.keep_placed_files().await;
    let (down, tried) = (
        Arc::new(AtomicBool::new(false)),
        Arc::new(AtomicUsize::new(0)),
    );
    let (is_down, count) = (down.clone(), tried.clone());
    let http = FakeGitHttp::builder(&world.host.s, &world.host.s.root().join("remotes"))
        .fault(move |request| {
            (request.is_push_rpc() && is_down.load(Ordering::SeqCst)).then(|| {
                count.fetch_add(1, Ordering::SeqCst);
                GitHttpFault::DropBeforeResponse
            })
        })
        .start();
    let session = world
        .ready(json!({"push": true, "repo_url": http.url("origin.git")}))
        .await;
    session.write("undone.txt", "1");
    let id = session.take(1, true).await;
    std::fs::remove_file(session.clone.join("undone.txt")).unwrap();
    down.store(true, Ordering::SeqCst);
    session.command().await;
    assert_eq!(tried.load(Ordering::SeqCst), 1);
    assert_eq!(world.stored(), [id]);
    drop(session);
    drop(http);
    world.finish().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_file_that_awman_placed_stays_out_also_if_the_host_ignores_it() {
    let world = World::start(
        "daemon::session_snapshots::a_file_that_awman_placed_stays_out_also_if_the_host_ignores_it",
    )
    .await;
    let env = world.host.s.env();
    let home = PathBuf::from(env.get("HOME").unwrap());
    let config = env.get("XDG_CONFIG_HOME");
    let config = config.map_or_else(|| home.join(".config"), PathBuf::from);
    assert!(config.starts_with(world.host.s.root()));
    std::fs::create_dir_all(config.join("git")).unwrap();
    std::fs::write(config.join("git/ignore"), "*\n").unwrap();
    let session = world.ready(json!({})).await;
    session.write("new.txt", "new");
    let id: SnapshotId = session.take(1, true).await.parse().unwrap();
    let files = world.remote(&["ls-tree", "-r", "--name-only", id.commit()]);
    assert_eq!(files, "a\nnew.txt");
    drop(session);
    world.finish().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn after_a_failed_store_the_objects_are_copied_again() {
    let world = World::start(
        "daemon::session_snapshots::after_a_failed_store_the_objects_are_copied_again",
    )
    .await;
    let session = world.ready(json!({})).await;
    let git = |args: &[&str]| world.git(&session.clone, args);
    session.write("gone.txt", "only in the history");
    git(&["add", "gone.txt"]);
    git(&["commit", "-q", "-m", "one"]);
    let object = git(&["rev-parse", "HEAD:gone.txt"]);
    git(&["rm", "-q", "gone.txt"]);
    git(&["commit", "-q", "-m", "two"]);
    let (directory, name) = object.split_at(2);
    let object = session
        .clone
        .join(".git/objects")
        .join(directory)
        .join(name);
    let whole = std::fs::read(&object).unwrap();
    std::fs::remove_file(&object).unwrap();
    std::fs::write(&object, "broken").unwrap();
    let (_, _, state) = session.post_settled(json!({"lease_epoch": 1})).await;
    assert_eq!(state["failure"]["code"], "push_failed", "{state}");
    std::fs::write(&object, whole).unwrap();
    session.take(1, true).await;
    drop(session);
    world.finish().await;
}

/// Whoever hears that a snapshot failed gets a new ID, also from one that was
/// being taken at that moment.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_snapshot_that_fails_while_the_next_is_taken_is_not_named_again() {
    let world = World::start(
        "daemon::session_snapshots::a_snapshot_that_fails_while_the_next_is_taken_is_not_named_again",
    )
    .await;
    let session = world.ready(json!({})).await;
    session.write("new.txt", "1");
    let held = world.hold_pushes();
    let hold = held.0.display();
    world.hook(&format!("[ -p '{hold}' ] && read line < '{hold}'; exit 1"));
    let body = json!({"lease_epoch": 1, "wait": false});
    let (_, first) = session.post(body.clone()).await;
    let first = first["id"].as_str().unwrap();
    // Nothing changes: Git ignores the pipe, and only waits for it.
    let fifo = block_listing(&session);
    let fail = async {
        wait_for_async("the files are read", Duration::from_secs(30), || async {
            (session.private_directories().len() == 2).then_some(())
        })
        .await;
        held.release();
        assert_eq!(session.settled(first).await["state"], "failed");
        world.hook("exit 0");
        unblock(&fifo);
    };
    let ((_, taken), ()) = tokio::join!(session.post(body), fail);
    assert_eq!(taken["changed"], true, "{taken}");
    let id = taken["id"].as_str().unwrap();
    assert_ne!(id, first);
    assert_eq!(session.settled(id).await["state"], "stored");
    drop(session);
    world.finish().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_refused_snapshot_keeps_the_objects_of_the_one_before() {
    let world = World::start(
        "daemon::session_snapshots::a_refused_snapshot_keeps_the_objects_of_the_one_before",
    )
    .await;
    let session = world.ready(json!({})).await;
    session.take(1, true).await;
    let kept = session.private_directories();
    assert_eq!(kept.len(), 1);
    let nested = session.clone.join("nested");
    std::fs::create_dir_all(&nested).unwrap();
    world.git(&nested, &["init", "-q"]);
    let refused = session.refused(json!({"lease_epoch": 1})).await;
    assert_eq!(refused, (409, "snapshot_incomplete".into()));
    assert_eq!(session.private_directories(), kept);
    let branch = "refs/heads/work/42";
    world.git(&session.clone, &["update-ref", "-d", branch]);
    let refused = session.refused(json!({"lease_epoch": 1})).await;
    assert_eq!(refused, (409, "snapshot_empty_repository".into()));
    assert_eq!(session.private_directories(), kept);
    drop(session);
    world.finish().await;
}

/// A caller that needs no old snapshot starts without one, maybe with the epoch
/// that it had before. What an earlier session left must not look newer.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_snapshot_is_newer_than_what_an_earlier_session_of_its_key_left() {
    let world = World::start(
        "daemon::session_snapshots::a_snapshot_is_newer_than_what_an_earlier_session_of_its_key_left",
    )
    .await;
    let earlier = world.ready(json!({"push": true})).await;
    earlier.write("a", "turn 1");
    earlier.take(1, true).await;
    earlier.write("a", "turn 2");
    earlier.command().await;
    earlier.close().await;
    assert_eq!(world.noted()[0].number(), 2);

    let session = world.ready(json!({"push": true})).await;
    session.write("new.txt", "turn 3");
    let id = session.take(1, true).await;
    assert_eq!(id.parse::<SnapshotId>().unwrap().number(), 3);
    let next = world.from(&id).await;
    assert_eq!(
        (next.read("a"), next.read("new.txt")),
        (Some("turn 2".into()), Some("turn 3".into()))
    );

    // A fork has numbers of its own, which go on as well.
    let fork = json!({"branch": "fork", "snapshots": {"key": "thread-42", "from": id}});
    let other = world
        .ready(json!({"branch": "other", "snapshots": {"key": "other"}}))
        .await;
    other.write("o", "o");
    let from = other.take(1, true).await;
    let mut fork = fork;
    fork["snapshots"]["from"] = json!(from);
    let fork = world.ready(fork).await;
    fork.write("new.txt", "forked");
    let id = fork.take(1, true).await;
    assert_eq!(id.parse::<SnapshotId>().unwrap().number(), 4);
    drop((earlier, session, next, other, fork));
    world.finish().await;
}

/// The owner on another machine is gone, and its daemon still pushes.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_push_that_ends_while_a_session_starts_is_not_missed() {
    let world = World::start(
        "daemon::session_snapshots::a_push_that_ends_while_a_session_starts_is_not_missed",
    )
    .await;
    let session = world.ready(json!({"push": true})).await;
    session.take(1, true).await;
    session.write("a", "turn 1");
    session.command().await;
    session.write("a", "turn 2");
    session.write("new.txt", "turn 2");
    let id = session.take(1, true).await;

    // The clone gets through, and the next fetch waits for the push.
    let (pushed, go_on) = std::sync::mpsc::channel::<()>();
    let go_on = std::sync::Mutex::new(go_on);
    let fetches = Arc::new(AtomicUsize::new(0));
    let seen = fetches.clone();
    let http = FakeGitHttp::builder(&world.host.s, &world.host.s.root().join("remotes"))
        .fault(move |request| {
            let fetch = request.path.ends_with("/git-upload-pack");
            if fetch && seen.fetch_add(1, Ordering::SeqCst) == 2 {
                // Until the push is over, or the test has failed.
                let _ = go_on.lock().unwrap().recv_timeout(Duration::from_secs(30));
            }
            None
        })
        .start();
    let next = world.ready(json!({"push": true, "repo_url": http.url("origin.git"),
        "snapshots": {"key": "thread-42", "from": id}}));
    let push = async {
        wait_for_async("the clone is made", Duration::from_secs(20), || async {
            (fetches.load(Ordering::SeqCst) > 2).then_some(())
        })
        .await;
        session.write("a", "turn 3");
        std::fs::remove_file(session.clone.join("new.txt")).unwrap();
        session.command().await;
        pushed.send(()).unwrap();
    };
    let (next, ()) = tokio::join!(next, push);
    assert_eq!(
        (next.head(), next.read("a"), next.read("new.txt")),
        (world.branch(), Some("turn 3".into()), None)
    );
    // Its own push is no conflict.
    next.write("a", "turn 4");
    next.command().await;
    assert_eq!(world.remote(&["show", "work/42:a"]), "turn 4");
    drop((session, next));
    drop(http);
    world.finish().await;
}

/// A caller gives a snapshot up that isn't there, so nothing else may say so.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_remote_that_is_away_does_not_make_a_snapshot_not_found() {
    let world = World::start(
        "daemon::session_snapshots::a_remote_that_is_away_does_not_make_a_snapshot_not_found",
    )
    .await;
    let session = world.ready(json!({})).await;
    session.write("new.txt", "new");
    let id = session.take(1, true).await;
    let fetches = Arc::new(AtomicUsize::new(0));
    let seen = fetches.clone();
    let http = FakeGitHttp::builder(&world.host.s, &world.host.s.root().join("remotes"))
        .fault(move |request| {
            let fetch = request.path.ends_with("/git-upload-pack");
            (fetch && seen.fetch_add(1, Ordering::SeqCst) >= 2)
                .then_some(GitHttpFault::DropBeforeResponse)
        })
        .start();
    let failed = world
        .session(json!({"repo_url": http.url("origin.git"),
            "snapshots": {"key": "thread-42", "from": id}}))
        .await;
    assert_eq!(failed["setup_status"], "failed", "{failed}");
    assert_eq!(failed["setup_error"]["stage"], "snapshot");
    assert_eq!(failed["setup_error"].get("code"), None, "{failed}");
    drop(session);
    drop(http);
    world.finish().await;
}
