//! Git index integrity across the builtin guest/host boundary (WI 0155).
//!
//! A builtin guest shares its checkout with the host over virtio-fs. Host Git
//! publishes its index by writing `index.lock` and renaming it over `index`,
//! which changes the object behind a name the guest kernel still has cached.
//! Before WI 0155 the guest's next open of that name failed with `ENOENT`
//! although the host index existed; Git reads a missing index as an empty one
//! and reports every tracked file as deleted and untracked.
//!
//! Each test launches real guests through the production builtin runtime and
//! then, deterministically and repeatedly: lets a guest look the index up,
//! replaces the index on the host, and has the guest open it again through
//! its cached entry. The host replaces the index three ways: a background
//! `git status` with optional locks ENABLED (the pre-fix TUI behavior), an
//! intentional `git add`, and a publication by another guest.
//!
//! The pinned guest image carries no Git executable. The guest therefore
//! performs Git's own file protocol on the index (`support/git-index.sh`), and
//! real host Git judges it: the bytes a guest read are fed back to
//! `git status` as `GIT_INDEX_FILE`, which is exactly the status a guest-side
//! Git would compute from what the guest saw. Staging and commit are checked
//! through an index the guest published with Git's lock-file protocol.

use crate::support;
use awman_test_support::capability::{Hypervisor, LocalGit};
use awman_test_support::fixtures::RepoBuilder;
use awman_test_support::{wait_for_with, Exit, OwnedChild, TestSandbox};
use std::cell::Cell;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

const GUEST_SCRIPT: &str = include_str!(concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../../tests/guest/support/git-index.sh"
));
/// Covers image import and guest boot before the first answer.
const BOOT: Duration = Duration::from_secs(180);
const STEP: Duration = Duration::from_secs(60);
/// Index opens per guest while the host keeps republishing the index: long
/// enough for several host publications to overlap them on a fast guest.
const SPIN: u32 = 3000;
/// Where the raw runtime mounts put the shared checkout. These tests prove
/// the builtin runtime's virtio-fs index coherence over ordinary read-write
/// bind mounts (the public runtime contract), not awman's Git layout: since
/// WI 0148 the final create boundary refuses a Git checkout bound at an
/// agent workspace path (`/workspace`) without a protected Git plan, and
/// builtin refuses writable protected plans until it is qualified
/// (`exec::protected_git`). The coherence property is unchanged by the
/// guest path.
const CHECKOUT: &str = "/checkout";

/// The host side of one shared checkout.
struct Checkout<'a> {
    s: &'a TestSandbox,
    /// Host working tree (a main checkout or a linked worktree).
    dir: PathBuf,
    /// This working tree's index file on the host.
    index: PathBuf,
    scratch: PathBuf,
    serial: Cell<u64>,
}

impl<'a> Checkout<'a> {
    fn new(s: &'a TestSandbox, dir: &Path) -> Self {
        let scratch = s.work().join("git-index-scratch");
        std::fs::create_dir_all(&scratch).unwrap();
        let relative = git(s, dir, None, &["rev-parse", "--git-path", "index"]);
        Checkout {
            s,
            dir: dir.to_path_buf(),
            index: dir.join(relative.trim()),
            scratch,
            serial: Cell::new(0),
        }
    }

    fn next(&self) -> u64 {
        self.serial.set(self.serial.get() + 1);
        self.serial.get()
    }

    fn index_bytes(&self) -> Vec<u8> {
        std::fs::read(&self.index).expect("the host index exists")
    }

    fn index_inode(&self) -> u64 {
        std::fs::metadata(&self.index)
            .expect("the host index exists")
            .ino()
    }

    /// `git status` with optional locks enabled, as sorted porcelain lines.
    fn status(&self) -> Vec<String> {
        porcelain(&git(
            self.s,
            &self.dir,
            None,
            &["status", "--porcelain", "--untracked-files=all"],
        ))
    }

    /// The status Git computes from an index with exactly these bytes: what a
    /// Git process in the guest would report from the index it read.
    fn status_from(&self, index_bytes: &[u8]) -> Vec<String> {
        let view = self.scratch.join(format!("view-{}", self.next()));
        std::fs::write(&view, index_bytes).unwrap();
        porcelain(&git(
            self.s,
            &self.dir,
            Some(&view),
            &["status", "--porcelain", "--untracked-files=all"],
        ))
    }

    /// A background observation that republishes the index: change a tracked
    /// file's timestamp (not its bytes) and run `git status`, which refreshes
    /// the cached stat data through `index.lock` + rename. Returns once the
    /// index is a different inode; `expected` must be reported every time.
    fn observe_until_replaced(&self, expected: &[&str]) {
        let before = self.index_inode();
        wait_for_with(
            "host `git status` to republish the index by rename",
            STEP,
            || {
                let stamp =
                    SystemTime::UNIX_EPOCH + Duration::from_secs(1_600_000_000 + self.next());
                std::fs::File::options()
                    .write(true)
                    .open(self.dir.join("tracked.txt"))
                    .and_then(|file| file.set_modified(stamp))
                    .expect("change the tracked file's timestamp");
                assert_eq!(
                    self.status(),
                    expected,
                    "host observation reported a wrong status"
                );
                (self.index_inode() != before).then_some(())
            },
            || format!("index inode stayed {before}"),
        );
    }

    /// An intentional host replacement: stage a new file.
    fn stage_on_host(&self, name: &str) {
        let before = self.index_inode();
        std::fs::write(self.dir.join(name), format!("{name}\n")).unwrap();
        git(self.s, &self.dir, None, &["add", "--", name]);
        assert_ne!(self.index_inode(), before, "git add republished the index");
    }

    /// A complete, valid index that additionally stages `name`, built with
    /// real Git from the current index without touching it.
    fn candidate_staging(&self, name: &str) -> Vec<u8> {
        let candidate = self.scratch.join(format!("candidate-{}", self.next()));
        std::fs::write(&candidate, self.index_bytes()).unwrap();
        std::fs::write(self.dir.join(name), format!("{name}\n")).unwrap();
        git(self.s, &self.dir, Some(&candidate), &["add", "--", name]);
        std::fs::read(&candidate).unwrap()
    }
}

/// One guest's command channel (`<work>/git-index-probe/<id>` ↔ `/probe/<id>`).
struct Guest<'a> {
    id: &'static str,
    probe: PathBuf,
    driver: &'a OwnedChild,
    sent: Cell<u32>,
}

impl Guest<'_> {
    /// Fail at once, with the driver's reason, if the guests are gone.
    fn driver_state(&self) {
        let stdout = self.driver.stdout_so_far();
        assert!(
            !stdout.contains("BLOCKED\t"),
            "BLOCKED[guest-driver]: {stdout}"
        );
        if stdout.contains("FAILED\t") || stdout.contains("VM_EXIT\t") {
            // The driver records each guest's own streams beside the probe.
            let work = self.probe.parent().and_then(Path::parent).unwrap();
            let guest_output = |stream: &str| {
                std::fs::read_to_string(work.join(format!("git-index-{}.{stream}", self.id)))
                    .unwrap_or_default()
            };
            panic!(
                "guest {} ended early.\ndriver stdout: {stdout}\ndriver stderr: {}\n\
                 guest stdout: {}\nguest stderr: {}",
                self.id,
                self.driver.stderr_so_far(),
                guest_output("stdout"),
                guest_output("stderr"),
            );
        }
    }

    fn wait_file(&self, name: &str, limit: Duration, expect_running: bool) -> String {
        let path = self.probe.join(name);
        wait_for_with(
            &format!("guest {} to write {name}", self.id),
            limit,
            || {
                if expect_running {
                    self.driver_state();
                }
                std::fs::read_to_string(&path).ok()
            },
            || {
                format!(
                    "driver stdout: {}\ndriver stderr: {}",
                    self.driver.stdout_so_far(),
                    self.driver.stderr_so_far()
                )
            },
        )
        .trim_end()
        .to_string()
    }

    /// Publish command `n` by rename; the guest never reads a partial file.
    fn send(&self, command: &str) -> u32 {
        let n = self.sent.get() + 1;
        self.sent.set(n);
        let staged = self.probe.join(format!("cmd-{n}.host"));
        std::fs::write(&staged, format!("{command}\n")).unwrap();
        std::fs::rename(&staged, self.probe.join(format!("cmd-{n}"))).unwrap();
        n
    }

    fn answer(&self, n: u32) -> String {
        self.wait_file(&format!("ack-{n}"), STEP, true)
    }

    fn call(&self, command: &str) -> String {
        let n = self.send(command);
        self.answer(n)
    }

    /// The guest opens the index by name and reads it. A failed open is the
    /// defect: guest Git would treat the index as empty.
    fn read_index(&self, when: &str) -> Vec<u8> {
        let n = self.send("read");
        let answer = self.answer(n);
        assert_eq!(
            answer, "ok",
            "guest {} could not open its Git index {when}: a guest Git would read an \
             empty index and report every tracked file deleted and untracked",
            self.id
        );
        std::fs::read(self.probe.join(format!("out-{n}"))).unwrap()
    }
}

fn git(s: &TestSandbox, dir: &Path, index: Option<&Path>, args: &[&str]) -> String {
    let mut command = s
        .command("git")
        .args(args)
        .current_dir(dir)
        .env("GIT_AUTHOR_NAME", "awman test")
        .env("GIT_AUTHOR_EMAIL", "test@awman.invalid")
        .env("GIT_COMMITTER_NAME", "awman test")
        .env("GIT_COMMITTER_EMAIL", "test@awman.invalid")
        // The replacement source under test: an observer that MAY rewrite
        // the index, as host tools and pre-fix awman did.
        .env("GIT_OPTIONAL_LOCKS", "1")
        .label(&format!("git {}", args.first().copied().unwrap_or("")));
    if let Some(index) = index {
        command = command.env("GIT_INDEX_FILE", index);
    }
    let output = command.run();
    output.assert_success();
    output.stdout_text()
}

fn porcelain(stdout: &str) -> Vec<String> {
    let mut lines: Vec<String> = stdout
        .lines()
        .filter(|line| !line.is_empty())
        .map(str::to_string)
        .collect();
    lines.sort();
    lines
}

/// Start the driver's `git-index` scenario: every guest gets `mounts` plus
/// its command channel, and runs in [`CHECKOUT`].
fn launch(s: &TestSandbox, mounts: &[(&Path, &str)], guests: &[&str]) -> (OwnedChild, PathBuf) {
    let archive = support::fixture(s);
    support::watch(s);
    let scripts = s.root().join("scripts");
    std::fs::create_dir_all(&scripts).unwrap();
    std::fs::write(scripts.join("git-index.sh"), GUEST_SCRIPT).unwrap();
    let probe = s.work().join("git-index-probe");
    let mut plan = format!("mount\t{}\t/probe\n", probe.display());
    for (host, guest) in mounts {
        plan.push_str(&format!("mount\t{}\t{guest}\n", host.display()));
    }
    for id in guests {
        std::fs::create_dir_all(probe.join(id)).unwrap();
        plan.push_str(&format!("vm\t{id}\t{CHECKOUT}\n"));
    }
    std::fs::write(s.work().join("git-index.plan"), plan).unwrap();
    let driver = s
        .command(support::guest_driver_exe())
        .args(["--scenario", "git-index", "--state-dir"])
        .arg(support::state(s))
        .arg("--archive")
        .arg(archive)
        .args(["--tag", "awman-test/guest:fixture", "--work"])
        .arg(s.work())
        .arg("--scripts")
        .arg(scripts)
        .label("guest driver git-index")
        .spawn();
    (driver, probe)
}

/// The proof shared by every layout. `expected_index_suffix` pins which
/// index the guest resolved (main `.git` or a worktree's admin directory).
fn prove(
    checkout: &Checkout<'_>,
    mut driver: OwnedChild,
    probe: &Path,
    ids: &[&'static str],
    expected_index_suffix: &str,
) {
    {
        let guests: Vec<Guest<'_>> = ids
            .iter()
            .copied()
            .map(|id| Guest {
                id,
                probe: probe.join(id),
                driver: &driver,
                sent: Cell::new(0),
            })
            .collect();
        for guest in &guests {
            let guest_index = guest.wait_file("ready", BOOT, true);
            assert!(
                guest_index.ends_with(expected_index_suffix),
                "guest {} resolved index {guest_index}",
                guest.id
            );
        }
        // Every guest must see exactly the host's index, and Git must compute
        // exactly `expected` from the bytes each guest read.
        let all_see = |expected: &[&str], when: &str| {
            assert_eq!(checkout.status(), expected, "host status {when}");
            let host = checkout.index_bytes();
            for guest in &guests {
                let seen = guest.read_index(when);
                assert!(
                    seen == host,
                    "guest {} read a different index than the host has {when} \
                     ({} vs {} bytes): stale or partial bytes",
                    guest.id,
                    seen.len(),
                    host.len()
                );
                assert_eq!(
                    checkout.status_from(&seen),
                    expected,
                    "status computed from the index guest {} read {when}",
                    guest.id
                );
            }
        };

        // Baseline. The read also leaves the index entry cached in each guest.
        all_see(&[], "at start");

        // Lookup → host replacement by a background status → access through
        // the cached entry, repeated. No sidebar or TUI is involved; this is
        // the host writer the guest cannot see.
        for round in 0..5 {
            checkout.observe_until_replaced(&[]);
            all_see(&[], &format!("after background status {round}"));
        }

        // Preserve a partial stage and an untracked file as well as newly
        // added entries. A replacement must never collapse the staged and
        // working-tree versions of the same path.
        std::fs::write(checkout.dir.join("tracked.txt"), "staged version\n").unwrap();
        git(
            checkout.s,
            &checkout.dir,
            None,
            &["add", "--", "tracked.txt"],
        );
        std::fs::write(checkout.dir.join("tracked.txt"), "unstaged version\n").unwrap();
        std::fs::write(checkout.dir.join("untracked.txt"), "untracked\n").unwrap();

        // An intentional host replacement, then more observation: all staged
        // entries must survive on the host and in every guest's view.
        checkout.stage_on_host("staged-by-host.txt");
        let host_staged = [
            "?? untracked.txt",
            "A  staged-by-host.txt",
            "MM tracked.txt",
        ];
        all_see(&host_staged, "after host git add");
        for round in 0..3 {
            checkout.observe_until_replaced(&host_staged);
            all_see(
                &host_staged,
                &format!("after status {round} with staged state"),
            );
        }

        // A guest publishes an index with Git's lock-file protocol. The host
        // and every other guest (which still has the old entry cached) must
        // then see exactly that index, with both staged entries.
        let publisher = &guests[0];
        let candidate = checkout.candidate_staging("staged-by-guest.txt");
        let n = publisher.sent.get() + 1;
        std::fs::write(publisher.probe.join(format!("candidate-{n}")), &candidate).unwrap();
        assert_eq!(publisher.call("publish"), "ok", "guest index publication");
        assert!(
            checkout.index_bytes() == candidate,
            "the host index is not the complete index the guest published"
        );
        let both_staged = [
            "?? untracked.txt",
            "A  staged-by-guest.txt",
            "A  staged-by-host.txt",
            "MM tracked.txt",
        ];
        all_see(&both_staged, "after a guest published the index");

        // `index.lock` is exclusive across the boundary in both directions.
        let lock = checkout.index.with_file_name("index.lock");
        let holder = guests.last().unwrap();
        std::fs::File::create_new(&lock).expect("host takes index.lock");
        assert_eq!(holder.call("lock"), "busy", "guest ignored the host's lock");
        assert!(
            lock.exists(),
            "a refused lock attempt removed the host's lock"
        );
        std::fs::remove_file(&lock).unwrap();
        assert_eq!(holder.call("lock"), "acquired");
        assert!(
            std::fs::File::create_new(&lock).is_err(),
            "the host could take a lock the guest holds"
        );
        std::fs::remove_file(&lock).unwrap();

        // Sustained: every guest opens the index in a tight loop while the
        // host keeps republishing it. Not one open may fail.
        let spins: Vec<u32> = guests
            .iter()
            .map(|guest| guest.send(&format!("spin {SPIN}")))
            .collect();
        let mut replacements = 0;
        wait_for_with(
            "the guests to finish opening the index under host observation",
            Duration::from_secs(150),
            || {
                checkout.observe_until_replaced(&both_staged);
                replacements += 1;
                guests
                    .iter()
                    .zip(&spins)
                    .all(|(guest, n)| {
                        guest.driver_state();
                        guest.probe.join(format!("ack-{n}")).exists()
                    })
                    .then_some(())
            },
            || driver.stdout_so_far(),
        );
        for (guest, n) in guests.iter().zip(&spins) {
            assert_eq!(
                guest.answer(*n),
                format!("spin {SPIN} 0"),
                "guest {} failed to open its index while the host observed: {}",
                guest.id,
                std::fs::read_to_string(guest.probe.join(format!("err-{n}"))).unwrap_or_default()
            );
        }
        assert!(
            replacements >= 3,
            "only {replacements} host replacements overlapped the guest opens"
        );
        all_see(&both_staged, "after sustained observation");

        // Commit on the host from the index the guest published.
        git(
            checkout.s,
            &checkout.dir,
            None,
            &["commit", "-q", "-m", "staged across the guest boundary"],
        );
        assert_eq!(
            porcelain(&git(
                checkout.s,
                &checkout.dir,
                None,
                &["show", "--name-only", "--format=", "HEAD"],
            )),
            ["staged-by-guest.txt", "staged-by-host.txt", "tracked.txt"],
            "the commit lost staged state"
        );
        assert_eq!(
            git(
                checkout.s,
                &checkout.dir,
                None,
                &["show", "HEAD:tracked.txt"]
            ),
            "staged version\n",
            "the commit used the unstaged working-tree version"
        );
        all_see(&[" M tracked.txt", "?? untracked.txt"], "after the commit");

        // Guests finish one after another, so the driver reports the first
        // exit while later guests are still answering.
        let exits: Vec<u32> = guests.iter().map(|guest| guest.send("exit")).collect();
        for (guest, n) in guests.iter().zip(exits) {
            assert_eq!(guest.wait_file(&format!("ack-{n}"), STEP, false), "bye");
        }
    }
    let exit = driver.wait(Duration::from_secs(120));
    let stdout = driver.stdout_so_far();
    assert_ne!(exit, Exit::Code(77), "BLOCKED[guest-driver]: {stdout}");
    assert_eq!(exit, Exit::Code(0), "{stdout}\n{}", driver.stderr_so_far());
    for id in ids {
        assert!(stdout.contains(&format!("VM_EXIT\t{id}\t0")), "{stdout}");
    }
    assert!(stdout.contains("LEFTOVER\t0"), "{stdout}");
}

fn repository<'a>(s: &'a TestSandbox, name: &str) -> awman_test_support::fixtures::Repo<'a> {
    // Report missing native infrastructure before trying host Git. The
    // manifest explicitly grants local Git to this guest suite.
    s.require::<Hypervisor>();
    s.require::<LocalGit>();
    RepoBuilder::new(s, name)
        .file("tracked.txt", "tracked\n")
        .file("src/lib.rs", "// source\n")
        .init()
}

/// A session in the main checkout: its index is `<checkout>/.git/index`.
#[test]
fn host_index_replacement_never_empties_the_guest_index_in_a_main_checkout() {
    let s = support::sandbox(
        "exec::git_index::host_index_replacement_never_empties_the_guest_index_in_a_main_checkout",
    );
    let repo = repository(&s, "checkout");
    let checkout = Checkout::new(&s, repo.path());
    let (driver, probe) = launch(&s, &[(repo.path(), CHECKOUT)], &["main"]);
    prove(&checkout, driver, &probe, &["main"], "/checkout/.git/index");
}

/// A session in a linked worktree: its own index lives in the main
/// repository's `.git/worktrees/<name>/`, which awman mounts at its
/// host-absolute path beside the worktree (`worktree_git_overlay`).
#[test]
fn host_index_replacement_never_empties_the_guest_index_in_a_linked_worktree() {
    let s = support::sandbox(
        "exec::git_index::host_index_replacement_never_empties_the_guest_index_in_a_linked_worktree",
    );
    let repo = repository(&s, "origin");
    let worktree = repo.worktree("linked", "linked-branch");
    // The guest resolves the pointer exactly as written, so the main `.git`
    // is mounted at the path the pointer spells (as awman does).
    let pointer = std::fs::read_to_string(worktree.join(".git")).unwrap();
    let admin = PathBuf::from(
        pointer
            .trim()
            .strip_prefix("gitdir: ")
            .expect("worktree pointer"),
    );
    assert!(
        admin.ends_with(".git/worktrees/linked"),
        "{}",
        admin.display()
    );
    let main_git_in_guest = admin.parent().unwrap().parent().unwrap().to_path_buf();
    let main_git_in_guest = main_git_in_guest.to_string_lossy().into_owned();
    let main_git_on_host = std::fs::canonicalize(&main_git_in_guest).unwrap();
    assert_eq!(
        main_git_on_host,
        std::fs::canonicalize(repo.path().join(".git")).unwrap()
    );
    let checkout = Checkout::new(&s, &worktree);
    assert!(
        checkout.index.ends_with("worktrees/linked/index"),
        "{}",
        checkout.index.display()
    );
    let (driver, probe) = launch(
        &s,
        &[
            (worktree.as_path(), CHECKOUT),
            (main_git_on_host.as_path(), main_git_in_guest.as_str()),
        ],
        &["linked"],
    );
    prove(
        &checkout,
        driver,
        &probe,
        &["linked"],
        "/.git/worktrees/linked/index",
    );
    // The main checkout's own index was never involved or damaged.
    assert_eq!(repo.git(&["status", "--porcelain"]), "");
}

/// Two sessions share one checkout and one index. Each has its own guest
/// kernel cache and its own host filesystem backend; a publication by one
/// guest is a replacement the other never performed.
#[test]
fn two_guests_sharing_one_checkout_keep_one_coherent_index() {
    let s = support::sandbox(
        "exec::git_index::two_guests_sharing_one_checkout_keep_one_coherent_index",
    );
    let repo = repository(&s, "shared");
    let checkout = Checkout::new(&s, repo.path());
    let (driver, probe) = launch(&s, &[(repo.path(), CHECKOUT)], &["first", "second"]);
    prove(
        &checkout,
        driver,
        &probe,
        &["first", "second"],
        "/checkout/.git/index",
    );
}
