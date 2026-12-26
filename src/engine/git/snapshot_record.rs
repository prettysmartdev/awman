//! What makes the next snapshot of a session cheap: awman's own copies of the
//! clone's Git objects, and its own record of the files it has read. Never the
//! agent's index, which can say anything.

use std::collections::HashMap;
use std::ffi::OsStr;
use std::fs;
use std::io::Read;
use std::path::Path;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use super::remote_push::RemotePushGit;
use super::snapshot::io;
use super::transport::{HostGitTransport, TransportGuard};
use super::GitEngine;
use crate::data::fs::work_tree::{WorkTree, WorkTreeEntry};
use crate::engine::error::EngineError;

type Result<T> = std::result::Result<T, EngineError>;

/// A file that changed less than this long before it was read is read again. A
/// clock may be coarse, and a program that writes through a memory map moves
/// the times only when the kernel has written the page out, every 30 seconds.
const SETTLED: Duration = Duration::from_secs(60);

/// More names than this in one directory of objects is no Git repository.
const MAX_NAMES: usize = 1_000_000;

/// Any write, rename or `chmod` changes one of these: a program can set the
/// time of the last change to the content, but not that of the inode.
#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(not(unix), allow(dead_code))]
pub(super) struct FileStamp {
    device: u64,
    inode: u64,
    size: u64,
    mode: u32,
    modified: (i64, i64),
    changed: (i64, i64),
}

impl FileStamp {
    #[cfg(unix)]
    pub(super) fn of(file: &fs::Metadata) -> Option<Self> {
        use std::os::unix::fs::MetadataExt;
        Some(Self {
            device: file.dev(),
            inode: file.ino(),
            size: file.size(),
            mode: file.mode(),
            modified: (file.mtime(), file.mtime_nsec()),
            changed: (file.ctime(), file.ctime_nsec()),
        })
    }

    /// Without the time of the inode's last change, nothing is certain.
    #[cfg(not(unix))]
    pub(super) fn of(_: &fs::Metadata) -> Option<Self> {
        None
    }

    fn settled(&self, now: SystemTime, after: Duration) -> bool {
        let Ok(now) = now.duration_since(UNIX_EPOCH) else {
            return false;
        };
        let before = now.saturating_sub(after).as_secs() as i64;
        self.modified.0 < before && self.changed.0 < before
    }
}

/// The files that awman has read, by path, each with its `<mode> <object>`.
#[derive(Debug, Clone)]
pub(super) struct FileRecord {
    files: HashMap<Vec<u8>, (FileStamp, String)>,
    settled: Duration,
}

impl Default for FileRecord {
    fn default() -> Self {
        Self {
            files: HashMap::new(),
            settled: SETTLED,
        }
    }
}

impl FileRecord {
    /// What the file held when it had the same stamp.
    pub(super) fn known(&self, path: &[u8], stamp: &FileStamp) -> Option<&str> {
        let (known, entry) = self.files.get(path)?;
        (known == stamp).then_some(entry)
    }

    /// `stamp` is from before the file was read, and so is `now`.
    pub(super) fn note(&mut self, path: &[u8], stamp: FileStamp, now: SystemTime, entry: String) {
        if stamp.settled(now, self.settled) {
            self.files.insert(path.to_vec(), (stamp, entry));
        }
    }
}

impl GitEngine {
    /// [`Self::isolate_remote_push_guarded`] for a snapshot. `kept` is the
    /// private directory of the one before: what is in it isn't copied again.
    pub fn isolate_snapshot(
        &self,
        repo: &Path,
        url: &str,
        transport: HostGitTransport,
        guard: TransportGuard,
        kept: Option<&RemotePushGit>,
    ) -> Result<RemotePushGit> {
        let objects = |to: &Path| {
            let kept = kept.map(|kept| kept.metadata_dir().join("objects"));
            bring_objects(repo, kept.as_deref(), to, &guard)
        };
        let mut git = self.isolate_with_objects(repo, url, transport, guard.clone(), &objects)?;
        if let Some(kept) = kept {
            git.files = kept.files.clone();
        }
        Ok(git)
    }
}

/// Copy the objects of the clone, or link those in `kept`. An object's name
/// tells what it holds, so a copy never gets old. These directories are only
/// ever read again by this daemon, so nothing has to reach the disk.
fn bring_objects(
    repo: &Path,
    kept: Option<&Path>,
    to: &Path,
    guard: &TransportGuard,
) -> Result<()> {
    let root = WorkTree::open(repo).map_err(io)?;
    let from = Path::new(".git/objects");
    let unsafe_directory = || EngineError::Git("unsafe Git objects directory".into());
    let names = root.list(from, MAX_NAMES).map_err(io)?;
    for directory in names.ok_or_else(unsafe_directory)? {
        // `info` can name objects elsewhere on the host.
        let hashed = directory.len() == 2 || directory == "pack";
        let Some(names) = root
            .list(&from.join(&directory), MAX_NAMES)
            .map_err(io)?
            .filter(|_| hashed)
        else {
            continue;
        };
        fs::create_dir_all(to.join(&directory)).map_err(io)?;
        for name in names.iter().filter(|name| is_object(name)) {
            guard.check()?;
            let below = Path::new(&directory).join(name);
            let link = |kept: &Path| fs::hard_link(kept.join(&below), to.join(&below)).is_ok();
            if kept.is_some_and(link) {
                continue;
            }
            match root.entry(&from.join(&below)).map_err(io)? {
                WorkTreeEntry::File { mut file, .. } => {
                    let mut copy = fs::File::create(to.join(&below)).map_err(io)?;
                    std::io::copy(&mut file.by_ref(), &mut copy).map_err(io)?;
                }
                // Git may be packing them at this moment.
                WorkTreeEntry::Absent => {}
                _ => return Err(unsafe_directory()),
            }
        }
    }
    Ok(())
}

/// And not a file that Git is still writing.
fn is_object(name: &OsStr) -> bool {
    let name = name.as_encoded_bytes();
    !name.starts_with(b"tmp_") && !name.ends_with(b".lock")
}

impl RemotePushGit {
    /// Forget the files whose content isn't in this private directory, and tell
    /// whether there were any.
    pub(super) fn forget_missing(&mut self, guard: &TransportGuard) -> Result<bool> {
        let object = |entry: &str| entry.split_once(' ').map(|(_, id)| id.to_owned());
        let mut asked = Vec::new();
        for (_, entry) in self.files.files.values() {
            asked.extend(object(entry).unwrap_or_default().into_bytes());
            asked.push(b'\n');
        }
        let args = ["cat-file", "--batch-check=%(objectname)"];
        let mut feed = |git: &mut dyn std::io::Write| git.write_all(&asked);
        let answer = self.snapshot_output(&args, Some(&mut feed), guard)?.stdout;
        let missing: std::collections::HashSet<_> = answer
            .split(|byte| *byte == b'\n')
            .filter_map(|line| line.strip_suffix(b" missing"))
            .map(|id| String::from_utf8_lossy(id).into_owned())
            .collect();
        let before = self.files.files.len();
        self.files
            .files
            .retain(|_, (_, entry)| object(entry).is_some_and(|id| !missing.contains(&id)));
        Ok(self.files.files.len() < before)
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::data::message::RecordingMessageSink;
    use crate::data::workspace_snapshot::{SnapshotKey, WorkspaceSnapshot};
    use crate::engine::git::snapshot::{GitRefs, SnapshotMethod};
    use crate::engine::git::transport::CredentialSource;
    use awman_test_support::fixtures::RepoBuilder;
    use awman_test_support::{TestCase, TestSandbox};

    #[test]
    fn only_a_file_that_has_been_left_alone_is_settled() {
        let stamp = |modified, changed| FileStamp {
            device: 1,
            inode: 1,
            size: 1,
            mode: 0o100644,
            modified: (modified, 0),
            changed: (changed, 0),
        };
        let now = UNIX_EPOCH + Duration::from_secs(1000);
        let settled = |modified, changed| stamp(modified, changed).settled(now, SETTLED);
        assert!(settled(939, 939));
        assert!(!settled(940, 1), "too close to tell");
        assert!(!settled(1, 940), "the time of the content was set back");
        assert!(!settled(2000, 1), "from the future");
    }

    #[test]
    fn a_file_is_read_again_only_if_it_changed() {
        let id = "engine::snapshot_record::a_file_is_read_again_only_if_it_changed";
        let sandbox = TestSandbox::for_test(TestCase::component(id));
        sandbox.require::<awman_test_support::capability::LocalGit>();
        let repo = RepoBuilder::new(&sandbox, "repo").file("a", "a").init();
        let bare = repo.bare_remote("origin");
        let env = sandbox.env().iter();
        let env = env.map(|(k, v)| (k.to_string_lossy().into(), v.to_string_lossy().into()));
        let method = GitRefs {
            engine: GitEngine::with_env(crate::data::config::env::EnvSnapshot::from_full_env(
                env.collect(),
            )),
            url: bare.to_str().unwrap().into(),
            transport: HostGitTransport::user(CredentialSource::Ambient).allow_local(),
        };
        let guard = TransportGuard::new(Default::default());
        let take = |last: Option<&(RemotePushGit, WorkspaceSnapshot)>, number| {
            let (url, transport) = (&method.url, method.transport.clone());
            let kept = last.map(|(git, _)| git);
            let mut git = method
                .engine
                .isolate_snapshot(repo.path(), url, transport, guard.clone(), kept)
                .unwrap();
            git.files.settled = Duration::ZERO;
            let (key, last) = (SnapshotKey::new("key"), last.map(|(_, taken)| taken));
            let taken = git.take_snapshot(&key, 1, number, last, &[], &guard);
            (git, taken.unwrap())
        };
        let stamp = |file: &str| {
            let path = repo.path().join(file);
            FileStamp::of(&fs::symlink_metadata(path).unwrap()).unwrap()
        };
        let settle = |file: &str| {
            awman_test_support::wait_for("a settled file", Duration::from_secs(5), || {
                let settled = stamp(file).settled(SystemTime::now(), Duration::ZERO);
                settled.then_some(())
            });
        };

        repo.write("new.txt", "same size 1");
        settle("new.txt");
        let (git, taken) = take(None, 1);
        let first = (git, taken.unwrap());
        assert!(first.0.files.known(b"new.txt", &stamp("new.txt")).is_some());
        // It isn't in this directory, so it was not read again.
        let (git, none) = take(Some(&first), 2);
        assert_eq!(none, None);
        let blob = repo.git(&["hash-object", "new.txt"]);
        let blob = format!("{}^{{blob}}", blob.trim());
        assert_eq!(git.resolve_object(&blob, &guard).unwrap(), None);
        let first = (git, first.1);

        // Another file changed: the commit holds both.
        repo.write("a", "b");
        let (git, taken) = take(Some(&first), 2);
        let second = (git, taken.unwrap());
        let sink = &mut RecordingMessageSink::new();
        let id = &second.1.id;
        method.store(&second.0, id, sink, &guard).unwrap();
        let content = sandbox
            .command("git")
            .args(["--git-dir", &method.url, "show"])
            .arg(format!("{}:new.txt", id.commit()))
            .run();
        content.assert_success();
        assert_eq!(content.stdout_text(), "same size 1");

        // The same size, and the time of the content set back.
        let path = repo.path().join("new.txt");
        let before = fs::metadata(&path).unwrap().modified().unwrap();
        repo.write("new.txt", "same size 2");
        let file = fs::File::options().write(true).open(&path).unwrap();
        file.set_modified(before).unwrap();
        drop(file);
        settle("new.txt");
        let (git, taken) = take(Some(&second), 3);
        let third = (git, taken.expect("the content changed"));
        // Only the mode.
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
        settle("new.txt");
        take(Some(&third), 4).1.expect("the mode changed");
        drop((first, second, third));
        sandbox.finish();
    }
}
