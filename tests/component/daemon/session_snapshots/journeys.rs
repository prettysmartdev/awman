//! A line of work that goes from machine to machine, with everything that can
//! happen in between.
use super::*;
use awman::command::commands::api_server::event_bus::EventBusSender;
use awman::command::commands::api_server::queue_worker::ApiCommandFrontendFactory;
use awman::command::interaction::InteractionDecision;
use awman::data::fs::api_command_log::CommandStateWriter;
use awman::data::fs::api_db::{CommandRecord, SqliteSessionStore};

const SUBJECT: &str = "awman workspace snapshot";

fn number(id: &str) -> u64 {
    id.parse::<SnapshotId>().unwrap().number()
}

impl World {
    /// Hold what creates refs on the remote, or what deletes them, until the
    /// pipe is written to.
    fn hold(&self, what: &str) -> Held {
        let root = self.host.s.root();
        let (fifo, waiting) = (root.join("hold"), root.join("waiting"));
        let _ = std::fs::remove_file(&waiting);
        nix::unistd::mkfifo(&fifo, nix::sys::stat::Mode::from_bits_truncate(0o600)).unwrap();
        let (fifo_name, waiting) = (fifo.display(), waiting.display());
        self.hook(&format!(
            "what=creates\nwhile read old new ref; do case $new in *[1-9a-f]*) ;; *) what=deletes;; esac; done\n\
             [ $what = {what} ] && [ -p '{fifo_name}' ] && {{ : > '{waiting}'; read line < '{fifo_name}'; }}; exit 0"
        ));
        Held(fifo)
    }

    async fn held(&self) {
        let waiting = self.host.s.root().join("waiting");
        wait_for_async("a push waits", Duration::from_secs(20), || async {
            waiting.exists().then_some(())
        })
        .await;
    }

    fn at(&self, path: &str, clone: &Path) -> Session<'_> {
        Session {
            world: self,
            path: path.into(),
            clone: clone.into(),
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn another_machine_goes_on_and_no_snapshot_gets_into_the_branch() {
    let mut world = World::start(
        "daemon::session_snapshots::journeys::another_machine_goes_on_and_no_snapshot_gets_into_the_branch",
    )
    .await;
    let session = world.ready(json!({"push": true})).await;
    session.write("committed.txt", "1");
    world.git(&session.clone, &["add", "committed.txt"]);
    world.git(&session.clone, &["commit", "-q", "-m", "the agent's"]);
    session.write("new.txt", "new");
    std::fs::remove_file(session.clone.join("a")).unwrap();
    let id = session.take(3, true).await;
    let head = session.head();
    drop(session);

    world.other_machine().await;
    let snapshots = json!({"key": "thread-42", "from": id});
    let next = world
        .ready(json!({"push": true, "snapshots": snapshots}))
        .await;
    assert_eq!(next.head(), head);
    let files = ["committed.txt", "new.txt", "a"].map(|file| next.read(file));
    assert_eq!(files, [Some("1".into()), Some("new".into()), None]);
    assert_eq!(next.take(3, false).await, id);
    next.write("new.txt", "newer");
    next.command().await;
    assert_eq!(world.remote(&["show", "work/42:new.txt"]), "newer");
    let history = world.remote(&["log", "--format=%s", "work/42"]);
    assert!(history.contains("the agent's"), "{history}");
    assert!(!history.contains(SUBJECT), "{history}");
    drop(next);
    world.finish().await;
}

/// The highest epoch says that no owner comes after it, and is stored nowhere.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_release_with_the_highest_epoch_locks_out_no_session() {
    let world = World::start(
        "daemon::session_snapshots::journeys::a_release_with_the_highest_epoch_locks_out_no_session",
    )
    .await;
    let session = world.ready(json!({})).await;
    session.write("new.txt", "1");
    let first = session.take(3, true).await;
    let released = world.release("origin.git", (1 << 53) - 1).await;
    assert_eq!(released, json!({"removed": 1, "failed": 0}));
    // Nothing changed, and the old ID is of no use.
    let again = session.take(3, true).await;
    assert_ne!(again, first);
    let next = world.from(&again).await;
    assert_eq!(next.read("new.txt"), Some("1".into()));

    world.release("origin.git", (1 << 53) - 1).await;
    let new = world.ready(json!({})).await;
    new.write("new.txt", "2");
    let low = new.take(0, true).await;
    let next = world.from(&low).await;
    assert_eq!(next.read("new.txt"), Some("2".into()));
    drop((session, new, next));
    world.finish().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_caller_that_keeps_each_id_one_call_late_loses_none() {
    let mut world = World::start(
        "daemon::session_snapshots::journeys::a_caller_that_keeps_each_id_one_call_late_loses_none",
    )
    .await;
    let session = world.ready(json!({})).await;
    let mut ids: Vec<String> = Vec::new();
    for n in 0..6 {
        session.write("new.txt", &n.to_string());
        let stored = ids.len().checked_sub(2).map(|kept| ids[kept].clone());
        let body = json!({"lease_epoch": 1, "stored": stored});
        let (id, _, state) = session.post_settled(body).await;
        assert_eq!(state["state"], "stored", "{state}");
        ids.push(id);
        let kept = &ids[ids.len().saturating_sub(3)..];
        wait_for_async("only older ones go", Duration::from_secs(10), || async {
            let there = world.stored();
            assert!(kept.iter().all(|id| there.contains(id)), "{there:?}");
            (there == kept).then_some(())
        })
        .await;
    }
    drop(session);
    // It dies with the second-last one stored.
    world.other_machine().await;
    let next = world.from(&ids[4]).await;
    assert_eq!(next.read("new.txt"), Some("4".into()));
    drop(next);
    world.finish().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_change_that_is_undone_and_made_again_is_not_lost() {
    let mut world = World::start(
        "daemon::session_snapshots::journeys::a_change_that_is_undone_and_made_again_is_not_lost",
    )
    .await;
    world.keep_placed_files().await;
    let session = world.ready(json!({"push": true})).await;
    session.write("again.txt", "same");
    let first = session.take(1, true).await;
    std::fs::remove_file(session.clone.join("again.txt")).unwrap();
    session.command().await;
    session.write("again.txt", "same");
    let again = session.take(1, true).await;
    assert_ne!(again, first);
    drop(session);
    world.other_machine().await;
    let next = world.from(&again).await;
    assert_eq!(next.read("again.txt"), Some("same".into()));
    drop(next);
    world.finish().await;
}

/// What the daemon logs, for a test process of its own.
#[derive(Clone, Default)]
struct Log(Arc<std::sync::Mutex<Vec<u8>>>);

impl Write for Log {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().write(bytes)
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl Log {
    fn start() -> Self {
        let log = Self::default();
        let writer = log.clone();
        tracing_subscriber::fmt()
            .with_ansi(false)
            .with_max_level(tracing_subscriber::filter::LevelFilter::WARN)
            .with_writer(move || writer.clone())
            .init();
        log
    }
    fn text(&self) -> String {
        String::from_utf8_lossy(&self.0.lock().unwrap()).into_owned()
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn work_that_somebody_else_pushed_is_kept_and_a_conflict_is_logged() {
    let log = Log::start();
    let world = World::start(
        "daemon::session_snapshots::journeys::work_that_somebody_else_pushed_is_kept_and_a_conflict_is_logged",
    )
    .await;
    let session = world.ready(json!({"push": true})).await;
    session.write("committed.txt", "1");
    world.git(&session.clone, &["add", "committed.txt"]);
    world.git(&session.clone, &["commit", "-q", "-m", "the agent's"]);
    let url = world.remote_dir();
    let url = url.to_str().unwrap();
    world.git(&session.clone, &["push", "-q", url, "HEAD:work/42"]);
    session.write("a", "mine");
    let id = session.take(1, true).await;
    let from = |branch: &str| {
        let snapshots = json!({"key": "thread-42", "from": id});
        world.ready(json!({"push": true, "branch": branch, "snapshots": snapshots}))
    };

    let theirs = world.push(|dir| std::fs::write(dir.join("theirs.txt"), "theirs").unwrap());
    let next = from("work/42").await;
    assert_eq!(next.head(), theirs);
    next.command().await;
    for (file, text) in [("a", "mine"), ("theirs.txt", "theirs")] {
        assert_eq!(world.remote(&["show", &format!("work/42:{file}")]), text);
    }
    // Without its note, that push looks like somebody else's too.
    for note in world.noted() {
        world.remote(&["update-ref", "-d", &note.ref_name()]);
    }

    // The same file, and then a branch that lost the agent's commit.
    let exactly = |next: &Session<'_>| {
        assert_eq!(next.head(), session.head());
        assert_eq!(
            (next.read("a"), next.read("theirs.txt")),
            (Some("mine".into()), None)
        );
    };
    let could_not = || log.text().matches("could not be merged").count();
    assert_eq!(could_not(), 0, "{}", log.text());
    world.push(|dir| std::fs::write(dir.join("a"), "theirs").unwrap());
    let next = from("work/42").await;
    exactly(&next);
    assert_eq!(could_not(), 1, "{}", log.text());
    world.remote(&["update-ref", "refs/heads/work/42", "refs/heads/main"]);
    world.push(|dir| std::fs::write(dir.join("other.txt"), "rewritten").unwrap());
    let next = from("work/42").await;
    exactly(&next);
    assert_eq!(could_not(), 2, "{}", log.text());
    drop((session, next));
    world.finish().await;
}

/// The caller has kept one, and the daemon ends while the next one is stored,
/// or while older ones are removed. What was on its way still arrives.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_kept_snapshot_survives_a_stop_between_any_two_steps() {
    let mut world = World::start(
        "daemon::session_snapshots::journeys::the_kept_snapshot_survives_a_stop_between_any_two_steps",
    )
    .await;
    let session = world.ready(json!({})).await;
    session.write("new.txt", "1");
    let old = session.take(1, true).await;
    session.write("new.txt", "2");
    let kept = session.take(1, true).await;
    let (path, clone) = (session.path.clone(), session.clone.clone());
    drop(session);
    let restored = async |world: &World, id: &str, text: &str| {
        let next = world.from(id).await;
        assert_eq!(next.read("new.txt"), Some(text.into()));
    };

    // Before the next one is stored: nothing was removed for it.
    let held = world.hold("creates");
    let session = world.at(&path, &clone);
    session.write("new.txt", "3");
    let body = json!({"lease_epoch": 1, "stored": kept, "wait": false});
    let (_, lost) = session.post(body.clone()).await;
    let lost = lost["id"].as_str().unwrap().to_owned();
    world.held().await;
    world.restart().await;
    assert_eq!(world.stored(), [old.clone(), kept.clone()]);
    restored(&world, &kept, "2").await;
    held.release();
    wait_for_async("the late push arrives", Duration::from_secs(20), || async {
        world.stored().contains(&lost).then_some(())
    })
    .await;

    // After that, while the older ones are removed.
    let held = world.hold("deletes");
    let session = world.at(&path, &clone);
    let (newer, _, state) = session.post_settled(body).await;
    assert_eq!(state["state"], "stored", "{state}");
    world.held().await;
    world.restart().await;
    restored(&world, &kept, "2").await;
    restored(&world, &newer, "3").await;
    held.release();
    wait_for_async("the late removal ends", Duration::from_secs(20), || async {
        (!world.stored().contains(&old)).then_some(())
    })
    .await;
    // The one that nobody knows goes with the next clean-up.
    let session = world.at(&path, &clone);
    let body = json!({"lease_epoch": 1, "stored": newer});
    session.post_settled(body).await;
    wait_for_async(
        "only the kept one is left",
        Duration::from_secs(20),
        || async { (world.stored() == std::slice::from_ref(&newer)).then_some(()) },
    )
    .await;

    // A release of an owner that has long been replaced.
    session.write("new.txt", "4");
    let last = session.take(2, true).await;
    let released = world.release("origin.git", 1).await;
    assert_eq!(released, json!({"removed": 1, "failed": 0}));
    drop(session);
    world.other_machine().await;
    restored(&world, &last, "4").await;
    world.finish().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_stop_while_a_command_is_pushed_brings_no_older_files_back() {
    let mut world = World::start(
        "daemon::session_snapshots::journeys::a_stop_while_a_command_is_pushed_brings_no_older_files_back",
    )
    .await;
    let session = world.ready(json!({"push": true})).await;
    session.write("a", "turn 1");
    session.write("new.txt", "turn 1");
    let id = session.take(1, true).await;
    session.write("a", "turn 2");
    std::fs::remove_file(session.clone.join("new.txt")).unwrap();
    let held = world.hold("creates");
    let session_id = session.path.rsplit('/').next().unwrap();
    let body = json!({"session_id": session_id, "subcommand": "exec prompt",
        "args": ["--agent", "claude", "go"]});
    let (status, created) = world.ask("POST", "/v1/worker/commands", Some(body)).await;
    assert_eq!(status, 202, "{created}");
    drop(session);
    world.held().await;

    // Neither the branch nor the note is there yet, so nothing is newer.
    world.other_machine().await;
    assert_eq!(world.remote(&["branch", "--list", "work/42"]), "");
    assert_eq!(world.stored(), std::slice::from_ref(&id));
    let next = world.from(&id).await;
    assert_eq!(next.read("new.txt"), Some("turn 1".into()));
    drop(next);
    held.release();
    // Both arrive together.
    wait_for_async("the late push arrives", Duration::from_secs(20), || async {
        (world.stored().len() == 2).then_some(())
    })
    .await;
    let next = world.from(&id).await;
    assert_eq!(
        (next.head(), next.read("a"), next.read("new.txt")),
        (world.branch(), Some("turn 2".into()), None)
    );
    drop(next);
    world.finish().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_snapshot_names_the_files_that_it_would_leave_out() {
    let world = World::start(
        "daemon::session_snapshots::journeys::a_snapshot_names_the_files_that_it_would_leave_out",
    )
    .await;
    let session = world.ready(json!({})).await;
    let git = |args: &[&str]| world.git(&session.clone, args);
    let kept = session.take(1, true).await;
    let incomplete = async |path: &str, reason: &str| {
        // With `stored`, so that something could be removed.
        let body = json!({"lease_epoch": 1, "stored": kept});
        let (status, answer) = session.post(body).await;
        let code = &answer["code"];
        assert_eq!((status, code), (409, &json!("snapshot_incomplete")));
        assert_eq!(answer["details"], json!({"path": path, "reason": reason}));
        assert_eq!(world.stored(), std::slice::from_ref(&kept));
    };
    let library = world.remote_dir();
    let allow = "protocol.file.allow=always";
    let library = library.to_str().unwrap();
    git(&["-c", allow, "submodule", "add", "-q", library, "sub"]);
    git(&["commit", "-q", "-m", "submodule"]);
    session.take(1, true).await;
    world.release_after(&kept).await;
    session.write("sub/a", "changed");
    incomplete("sub", "submodule_changes").await;
    session.write("sub/a", "a");

    std::fs::create_dir_all(session.clone.join("dir")).unwrap();
    session.write("dir/f", "f");
    git(&["add", "dir"]);
    git(&["commit", "-q", "-m", "directory"]);
    git(&["sparse-checkout", "set", "--no-cone", "/*", "!/dir/"]);
    incomplete("dir/f", "sparse_checkout").await;
    git(&["sparse-checkout", "set", "--no-cone", "/*"]);
    let id = session.take(1, true).await;
    let next = world.from(&id).await;
    assert_eq!(next.read("dir/f"), Some("f".into()));
    drop((session, next));
    world.finish().await;
}

impl World {
    /// Remove by hand what is newer than `kept`.
    async fn release_after(&self, kept: &str) {
        for id in self.stored().iter().filter(|id| *id != kept) {
            let name = id.parse::<SnapshotId>().unwrap().ref_name();
            self.remote(&["update-ref", "-d", &name]);
        }
    }
}

/// `HEAD` is where the agent put it, by whatever way.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_agent_may_switch_reset_and_rebase_between_snapshots() {
    let world = World::start(
        "daemon::session_snapshots::journeys::an_agent_may_switch_reset_and_rebase_between_snapshots",
    )
    .await;
    let session = world.ready(json!({})).await;
    let git = |args: &[&str]| world.git(&session.clone, args);
    session.write("a", "mine");
    git(&["commit", "-q", "-a", "-m", "mine"]);
    let base = git(&["rev-parse", "HEAD~1"]);
    session.take(1, true).await;
    let check = async |what: &str, file: &str| {
        session.write("new.txt", what);
        let id = session.take(1, true).await;
        let next = world.from(&id).await;
        assert_eq!(next.head(), session.head(), "{what}");
        assert_eq!(next.read("a"), session.read("a"), "{what}");
        assert_eq!(next.read(file), session.read(file), "{what}");
        let branch = world.git(&next.clone, &["branch", "--show-current"]);
        assert_eq!(branch, "work/42", "{what}");
        number(&id)
    };
    git(&["switch", "-q", "-c", "elsewhere", &base]);
    session.write("a", "theirs");
    git(&["commit", "-q", "-a", "-m", "theirs"]);
    assert_eq!(check("switched", "new.txt").await, 2);
    git(&["reset", "-q", "--hard", &base]);
    assert_eq!(check("reset", "a").await, 3);

    // A rebase that stops at a conflict: `HEAD` is on no branch.
    git(&["reset", "-q", "--hard", "elsewhere@{1}"]);
    let rebase = world.host.s.command("git").args([
        "-c",
        "user.name=t",
        "-c",
        "user.email=t@awman.invalid",
        "rebase",
        "-q",
        "work/42",
    ]);
    let stopped = rebase.current_dir(&session.clone).run();
    assert!(!stopped.exit.success(), "the rebase found no conflict");
    assert!(session.read("a").unwrap().contains("<<<<<<<"));
    assert_eq!(git(&["branch", "--show-current"]), "");
    assert_eq!(check("rebasing", "a").await, 4);
    assert!(session.clone.join(".git/rebase-merge").is_dir());
    drop(session);
    world.finish().await;
}

/// Ends the task that would run a pushed command, which the daemon treats as a
/// crash of the whole worker.
struct Crashing;

impl ApiCommandFrontendFactory for Crashing {
    type Frontend = <ApiFrontendFactory as ApiCommandFrontendFactory>::Frontend;

    fn frontend_for(
        &self,
        _: &CommandRecord,
        _: EventBusSender,
        _: CommandStateWriter,
        _: InteractionDecision,
        _: &Arc<SqliteSessionStore>,
    ) -> Self::Frontend {
        panic!("the test crashes the worker")
    }
}

/// `feature_degraded`, which tells a caller to come back: `feature_disabled`
/// would mean that this daemon takes no such work.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_worker_that_recovers_from_a_crash_takes_no_snapshot() {
    let mut world = World::start(
        "daemon::session_snapshots::journeys::a_worker_that_recovers_from_a_crash_takes_no_snapshot",
    )
    .await;
    world.stop().await;
    let (config, methods) = (world.host.config.clone(), SnapshotMethods::default());
    let api = Api::restart_hosted(&world.host.s, config, Crashing, methods);
    world.host.server = Some(api.await);
    world.listen().await;
    let session = world.ready(json!({})).await;
    session.write("new.txt", "1");
    let id = session.take(1, true).await;
    let session_id = session.path.rsplit('/').next().unwrap();
    let body = json!({"session_id": session_id, "subcommand": "exec prompt",
        "args": ["--agent", "claude", "go"]});
    let (status, created) = world.ask("POST", "/v1/worker/commands", Some(body)).await;
    assert_eq!(status, 202, "{created}");
    wait_for_async("the worker crashed", Duration::from_secs(20), || async {
        let (_, status) = world.ask("GET", "/v1/status", None).await;
        (status["features"]["worker"]["state"] == "degraded").then_some(())
    })
    .await;

    session.write("new.txt", "2");
    let refused = session.refused(json!({"lease_epoch": 1})).await;
    assert_eq!(refused, (503, "feature_degraded".into()));
    let release = json!({"repo_url": world.host.url, "key": "thread-42",
        "lease_epoch": 1, "keep": null});
    let (status, answer) = world.ask("POST", RELEASE, Some(release)).await;
    let code = &answer["code"];
    assert_eq!((status, code), (503, &json!("feature_degraded")));
    // Reading goes on.
    assert_eq!(session.get(&id, 0).await.1["state"], "stored");
    assert_eq!(world.stored(), [id]);
    drop(session);
    world.finish().await;
}
