//! What a long line of work leaves on the remote: neither the number of refs
//! nor of commits may grow with the number of snapshots or of pushed commands.
use super::*;

/// The kept one, the one after it, which was just stored, and the one before
/// both, which the clean-up behind the answer may not have removed yet.
const MOST_REFS: usize = 3;

impl World {
    /// The commits that the remote still has and no branch holds, once it has
    /// thrown away what nothing points to.
    fn commits_beside_branches(&self) -> Vec<String> {
        self.remote(&["gc", "-q", "--prune=now"]);
        let kind = "--batch-check=%(objecttype) %(objectname)";
        let objects = self.remote(&["cat-file", kind, "--batch-all-objects"]);
        let branches = self.remote(&["rev-list", "--branches"]);
        let commits = objects.lines().filter_map(|o| o.strip_prefix("commit "));
        let held: Vec<_> = branches.lines().collect();
        let beside = commits.filter(|commit| !held.contains(commit));
        beside.map(str::to_owned).collect()
    }
}

/// Each case goes on where the one before it ended, so that together they are
/// one line of work. One test can't hold it: the daemon starts some twenty
/// processes for each snapshot, and a component test has a minute.
/// A case is short enough for that when other tests keep the machine busy.
const SNAPSHOTS: u64 = 1000;
#[cfg(not(target_os = "macos"))]
const SNAPSHOTS_PER_CASE: u64 = 25;
const COMMANDS: u64 = 100;
#[cfg(not(target_os = "macos"))]
const COMMANDS_PER_CASE: u64 = 5;

#[cfg(not(target_os = "macos"))]
async fn snapshots_leave_a_bounded_remote(id: &'static str, case: u64) {
    snapshots_from(id, case * SNAPSHOTS_PER_CASE, SNAPSHOTS_PER_CASE).await;
}

async fn snapshots_from(id: &'static str, before: u64, count: u64) {
    assert!(before < SNAPSHOTS);
    let mut world = World::start(id).await;
    let mut kept = Value::Null;
    if before > 0 {
        // What the earlier ones have left: the snapshot that the caller kept.
        let main = world.remote(&["rev-parse", "main"]);
        let tree = format!("{main}^{{tree}}");
        let commit = world.remote(&["commit-tree", &tree, "-p", &main, "-m", "earlier"]);
        let last = SnapshotId::new(SnapshotKey::new("thread-42"), 1, before, &commit).unwrap();
        world.remote(&["update-ref", &last.ref_name(), &commit]);
        kept = json!(last.to_string());
    }
    let session = world.ready(json!({})).await;
    for number in before + 1..=before + count {
        session.write("new.txt", &format!("version {number}"));
        let body = json!({"lease_epoch": 1, "stored": kept});
        let (taken, new, state) = session.post_settled(body).await;
        assert_eq!((new, &state["state"]), (json!(true), &json!("stored")));
        assert_eq!(taken.parse::<SnapshotId>().unwrap().number(), number);
        let refs = world.stored();
        assert!(refs.len() <= MOST_REFS, "{number}: {refs:?}");
        kept = json!(taken);
    }
    let beside = world.commits_beside_branches();
    assert!(beside.len() <= MOST_REFS, "{beside:?}");

    drop(session);
    world.other_machine().await;
    let last = format!("version {}", before + count);
    let next = world.from(kept.as_str().unwrap()).await;
    assert_eq!(next.read("new.txt"), Some(last));
    drop(next);
    // Ended work leaves nothing.
    assert_eq!(world.release("origin.git", 1).await["failed"], 0);
    assert_eq!(world.stored(), [""; 0]);
    assert_eq!(world.commits_beside_branches(), [""; 0]);
    world.finish().await;
}

#[cfg(not(target_os = "macos"))]
async fn pushed_commands_leave_one_note(id: &'static str, case: u64) {
    pushed_commands_from(id, case * COMMANDS_PER_CASE, COMMANDS_PER_CASE).await;
}

async fn pushed_commands_from(id: &'static str, before: u64, count: u64) {
    assert!(before < COMMANDS);
    let world = World::start(id).await;
    if before > 0 {
        // The branch and the note that the earlier ones have left.
        let pushed = world.push(|dir| std::fs::write(dir.join("a"), "earlier").unwrap());
        world.note_own(1, before, &pushed);
    }
    let session = world.ready(json!({"push": true})).await;
    session.write("new.txt", "a snapshot");
    let snapshot = session.take(1, true).await;
    for number in before + 1..=before + count {
        session.write("a", &format!("turn {number}"));
        session.command().await;
        assert_eq!(
            world.remote(&["show", "work/42:a"]),
            format!("turn {number}")
        );
        // The one before it goes in the background.
        world.one_noted(&world.branch()).await;
    }
    assert_eq!(world.stored().len(), 2, "the snapshot and the last note");
    let next = world.from(&snapshot).await;
    assert_eq!(next.head(), world.branch());
    let released = world.release("origin.git", 1).await;
    assert_eq!(released, json!({"removed": 2, "failed": 0}));
    assert_eq!(world.stored(), [""; 0]);
    drop((session, next));
    world.finish().await;
}

#[cfg(not(target_os = "macos"))]
macro_rules! cases {
    ($run:ident: $($name:ident $case:literal)*) => {$(
        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn $name() {
            let id = concat!("daemon::session_snapshots::scale::", stringify!($name));
            $run(id, $case).await;
        }
    )*};
}

// The whole line runs where a snapshot's processes start quickly. Elsewhere
// starting them takes most of a case's minute, and a short line from the
// middle of the work is run instead.
#[cfg(not(target_os = "macos"))]
cases!(snapshots_leave_a_bounded_remote:
    snapshots_0001_to_0025 0
    snapshots_0026_to_0050 1
    snapshots_0051_to_0075 2
    snapshots_0076_to_0100 3
    snapshots_0101_to_0125 4
    snapshots_0126_to_0150 5
    snapshots_0151_to_0175 6
    snapshots_0176_to_0200 7
    snapshots_0201_to_0225 8
    snapshots_0226_to_0250 9
    snapshots_0251_to_0275 10
    snapshots_0276_to_0300 11
    snapshots_0301_to_0325 12
    snapshots_0326_to_0350 13
    snapshots_0351_to_0375 14
    snapshots_0376_to_0400 15
    snapshots_0401_to_0425 16
    snapshots_0426_to_0450 17
    snapshots_0451_to_0475 18
    snapshots_0476_to_0500 19
    snapshots_0501_to_0525 20
    snapshots_0526_to_0550 21
    snapshots_0551_to_0575 22
    snapshots_0576_to_0600 23
    snapshots_0601_to_0625 24
    snapshots_0626_to_0650 25
    snapshots_0651_to_0675 26
    snapshots_0676_to_0700 27
    snapshots_0701_to_0725 28
    snapshots_0726_to_0750 29
    snapshots_0751_to_0775 30
    snapshots_0776_to_0800 31
    snapshots_0801_to_0825 32
    snapshots_0826_to_0850 33
    snapshots_0851_to_0875 34
    snapshots_0876_to_0900 35
    snapshots_0901_to_0925 36
    snapshots_0926_to_0950 37
    snapshots_0951_to_0975 38
    snapshots_0976_to_1000 39
);

#[cfg(not(target_os = "macos"))]
cases!(pushed_commands_leave_one_note:
    pushed_commands_001_to_005 0
    pushed_commands_006_to_010 1
    pushed_commands_011_to_015 2
    pushed_commands_016_to_020 3
    pushed_commands_021_to_025 4
    pushed_commands_026_to_030 5
    pushed_commands_031_to_035 6
    pushed_commands_036_to_040 7
    pushed_commands_041_to_045 8
    pushed_commands_046_to_050 9
    pushed_commands_051_to_055 10
    pushed_commands_056_to_060 11
    pushed_commands_061_to_065 12
    pushed_commands_066_to_070 13
    pushed_commands_071_to_075 14
    pushed_commands_076_to_080 15
    pushed_commands_081_to_085 16
    pushed_commands_086_to_090 17
    pushed_commands_091_to_095 18
    pushed_commands_096_to_100 19
);

#[cfg(target_os = "macos")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_short_line_of_snapshots() {
    let id = "daemon::session_snapshots::scale::a_short_line_of_snapshots";
    snapshots_from(id, 500, 5).await;
}

#[cfg(target_os = "macos")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_short_line_of_pushed_commands() {
    let id = "daemon::session_snapshots::scale::a_short_line_of_pushed_commands";
    pushed_commands_from(id, 50, 3).await;
}
