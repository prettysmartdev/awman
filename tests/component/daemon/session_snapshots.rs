//! Workspace snapshots of sessions over the daemon's API: creating a session
//! with them, taking one, and starting another session from it.
#![cfg(unix)]
use super::lease_exec::{Host, Options};
use super::session_git_auth::{assert_not_persisted, git_auth, sandbox, start, with_helper, TOKEN};
use super::support::{Api, Served};
use awman::command::daemon_api::keys;
use awman::data::workspace_snapshot::{SnapshotId, SnapshotKey};
use awman_test_support::fakes::{FakeGitHttp, GitHttpFault};
use awman_test_support::wait_for_async;
use serde_json::{json, Value};
use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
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
}

impl World {
    async fn start(id: &'static str) -> Self {
        let options = Options {
            pull: false,
            push_sessions: true,
            ..Options::default()
        };
        let host = Host::start(id, options, |_| {}, |_| {}).await;
        let mut world = Self { host, owner: None };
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
        let config = self.host.config.clone();
        self.host.server = Some(Api::restart_with_config(&self.host.s, config).await);
        self.listen().await;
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

    /// Take one that has to be stored, and return its ID.
    async fn take(&self, epoch: u64, changed: bool) -> String {
        let (status, taken) = self.post(json!({"lease_epoch": epoch})).await;
        let id = taken["id"].as_str().unwrap_or_default().to_owned();
        let expected = json!({"id": id, "state": "stored", "changed": changed, "failure": null});
        assert_eq!((status, taken), (200, expected));
        id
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
    let (_, stored) = session.get(&second_id, 4000).await;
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
    let (_, state) = session.get(last["id"].as_str().unwrap(), 4000).await;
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
            let push = request.service() == Some("git-receive-pack");
            (push && !once.swap(true, Ordering::SeqCst)).then_some(GitHttpFault::DropBeforeResponse)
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
    let (status, taken) = session
        .post(json!({"lease_epoch": 1, "git_auth": auth}))
        .await;
    assert_eq!(
        (status, &taken["state"]),
        (200, &json!("stored")),
        "{taken}"
    );
    assert_eq!(world.stored().len(), 2);
    let refused = session.refused(json!({"lease_epoch": 1})).await;
    assert_eq!(refused, (409, "credentials_lost".into()));
    // Ones that the remote refuses.
    session.write("new.txt", "3");
    let wrong = "test-secret-snapshot-wrong";
    world.host.s.redact(wrong);
    let (_, failed) = session
        .post(json!({"lease_epoch": 1, "git_auth": git_auth(wrong)}))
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
    let (_, last) = session.get(&ids[2], 4000).await;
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
