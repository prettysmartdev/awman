//! Tell whether the submodules of a workspace hold work that a snapshot would
//! lose. A submodule is the agent's too, also while this looks at it: awman
//! opens each file itself, without following links, and Git runs only on
//! private copies, with none of the submodule's own configuration.

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::ffi::OsString;
use std::fs;
use std::io::Read;
use std::path::{Component, Path, PathBuf};

use super::file_list::nul_separated;
use super::remote_push::{RemotePushGit, PRIVATE_PREFIX};
use super::snapshot::{io, split_entry, write_entry, Reading, Submodules, Tracked};
use super::snapshot_record::copy_file;
use super::transport::TransportGuard;
use crate::data::fs::work_tree::{WorkTree, WorkTreeEntry};
use crate::data::workspace_snapshot::SnapshotGap;
use crate::engine::error::EngineError;

type Result<T> = std::result::Result<T, EngineError>;

/// What all submodules of one snapshot may cost together. More is refused, so
/// that an agent can't keep the daemon busy or fill its disk.
const MAX_SUBMODULES: usize = 100;
const MAX_COPIED_BYTES: u64 = 1 << 30;
/// Copied files, and entries of the work trees.
const MAX_ENTRIES: usize = 200_000;
/// Linux allows 4096, and the private copy has a longer path.
const MAX_PATH_BYTES: usize = 3000;

struct Limits {
    submodules: usize,
    bytes: u64,
    entries: usize,
}

impl RemotePushGit {
    /// Fail unless each submodule is at the commit given with it and has
    /// nothing else but files that Git ignores, and so have those in it.
    ///
    /// An error names only the submodule, never a path inside it.
    pub(super) fn check_submodules(
        &self,
        mut submodules: Submodules,
        guard: &TransportGuard,
    ) -> Result<()> {
        let mut limits = Limits {
            submodules: MAX_SUBMODULES,
            bytes: MAX_COPIED_BYTES,
            entries: MAX_ENTRIES,
        };
        let mut seen = HashSet::new();
        while let Some((path, commit)) = submodules.pop() {
            let name = || String::from_utf8_lossy(&path).into_owned();
            match self.clean_submodule(&path, &commit, &mut limits, &mut seen, guard) {
                Ok(Some(nested)) => {
                    let below = |inner: Vec<u8>| [&path[..], b"/", &inner].concat();
                    submodules.extend(nested.into_iter().map(|(p, commit)| (below(p), commit)));
                }
                Ok(None) | Err(EngineError::SnapshotIncomplete { .. }) => {
                    return Err(EngineError::SnapshotIncomplete {
                        path: name(),
                        reason: SnapshotGap::SubmoduleChanges,
                    })
                }
                Err(EngineError::SnapshotWorkspaceChanged { .. }) => {
                    return Err(EngineError::SnapshotWorkspaceChanged { path: name() })
                }
                Err(error) => return Err(error),
            }
        }
        Ok(())
    }

    /// The submodules in this one, or `None` if it isn't clean, can't be read
    /// or costs too much. An error is a fault of this machine.
    fn clean_submodule(
        &self,
        path: &[u8],
        commit: &str,
        limits: &mut Limits,
        seen: &mut HashSet<PathBuf>,
        guard: &TransportGuard,
    ) -> Result<Option<Submodules>> {
        let root = WorkTree::open(&self.repo).map_err(io)?;
        let tree = super::path_from_git_bytes(path);
        let Some(metadata) = submodule_metadata(&root, &tree) else {
            return Ok(None);
        };
        // Git never shares one of these, so nothing has to be copied twice.
        if limits.submodules == 0 || !seen.insert(metadata.clone()) {
            return Ok(None);
        }
        limits.submodules -= 1;
        let private = tempfile::Builder::new()
            .prefix(PRIVATE_PREFIX)
            .tempdir_in(self.metadata_dir().parent().expect("made in a directory"))
            .map_err(io)?;
        let (dir, files) = (private.path().join("git"), private.path().join("files"));
        for made in [&dir.join("refs"), &dir.join("info"), &files] {
            fs::create_dir_all(made).map_err(io)?;
        }
        let format = match commit.len() {
            64 => "1\n[extensions]\nobjectformat = sha256\n",
            _ => "0\n",
        };
        let config = format!("[core]\nbare = false\nrepositoryformatversion = {format}");
        fs::write(dir.join("config"), config).map_err(io)?;
        let mut names: Vec<OsString> = ["HEAD", "packed-refs", "refs", "objects", "index"]
            .map(OsString::from)
            .into();
        names.push("info/exclude".into());
        // The other part of a split index.
        let Ok(Some(listed)) = root.list(&metadata, limits.entries) else {
            return Ok(None);
        };
        let shared = |name: &OsString| name.as_encoded_bytes().starts_with(b"sharedindex.");
        names.extend(listed.into_iter().filter(shared));
        for name in names {
            if !limits.copy(&root, &metadata.join(&name), &dir.join(&name), guard)? {
                return Ok(None);
            }
        }

        let private = private.path().file_name().expect("a directory's name");
        let below = |option, name| format!("--{option}=../{}/{name}", private.to_string_lossy());
        let place = [&*below("git-dir", "git"), &*below("work-tree", "files")];
        // What these can't read, they can't show to be unchanged either.
        let read = |args: &[&str], input: Option<&[u8]>| -> Result<Option<Vec<u8>>> {
            let args = [&place[..], args].concat();
            let output = match input {
                Some(bytes) => {
                    self.snapshot_output(&args, Some(&mut |git| git.write_all(bytes)), guard)?
                }
                None => self.snapshot_output(&args, None, guard)?,
            };
            // `check-ignore` ends with 1 if it has nothing to say.
            let done =
                output.status.success() || (input.is_some() && output.status.code() == Some(1));
            Ok(done.then_some(output.stdout))
        };
        let head = read(&["rev-parse", "--verify", "--quiet", "HEAD^{commit}"], None)?;
        if head.is_none_or(|head| head.trim_ascii() != commit.as_bytes()) {
            return Ok(None);
        }
        let committed = read(&["ls-tree", "-r", "-z", "HEAD"], None)?;
        let staged = read(&["ls-files", "--stage", "-z"], None)?;
        let (Some(committed), Some(staged)) = (committed, staged) else {
            return Ok(None);
        };
        let mut expected = Vec::new();
        let mut tracked = BTreeMap::new();
        for line in nul_separated(&committed) {
            // `<mode> <type> <object>`
            let (_, path) = split_entry(line)?;
            let fields = String::from_utf8_lossy(&line[..line.len() - path.len() - 1]);
            let fields: Vec<_> = fields.split(' ').collect();
            let entry = format!("{} {}", fields[0], fields[fields.len() - 1]);
            write_entry(&mut expected, &entry, path);
            let sparse = false;
            tracked.insert(path.to_vec(), Some(Tracked { entry, sparse }));
        }
        let mut index = Vec::new();
        for line in nul_separated(&staged) {
            let (entry, path) = split_entry(line)?;
            write_entry(&mut index, &entry, path);
        }
        if index != expected {
            return Ok(None);
        }
        let (found, nested) = match self.store_files(
            &tree,
            &place,
            &tracked,
            Reading::Limited(&mut limits.bytes),
            guard,
        ) {
            Err(EngineError::Io { .. }) => return Ok(None),
            result => result?,
        };
        let sorted = |entries| nul_separated(entries).collect::<BTreeSet<_>>();
        if sorted(&found) != sorted(&expected) {
            return Ok(None);
        }

        // Git would list what else there is by path. Ask it only which names
        // are ignored, in a directory with nothing but the ignore files.
        let mut level = vec![Vec::new()];
        while !level.is_empty() {
            guard.check()?;
            let mut others = Vec::new();
            for dir in std::mem::take(&mut level) {
                let at = tree.join(super::path_from_git_bytes(&dir));
                let Ok(Some(names)) = root.list(&at, limits.entries) else {
                    return Ok(None);
                };
                limits.entries -= names.len();
                for name in names {
                    let mut path: Vec<u8> = dir.clone();
                    path.extend_from_slice(name.as_encoded_bytes());
                    let to = files.join(super::path_from_git_bytes(&path));
                    let from = at.join(&name);
                    // Git doesn't follow a link to one.
                    let is_link = || matches!(root.entry(&from), Ok(WorkTreeEntry::Link(_)));
                    if name == ".gitignore"
                        && !is_link()
                        && !limits.copy(&root, &from, &to, guard)?
                    {
                        return Ok(None);
                    }
                    if tracked.contains_key(&path) || path == b".git" {
                        continue;
                    }
                    let is_dir = match root.entry(&from) {
                        // Git doesn't list these either.
                        Ok(WorkTreeEntry::Absent | WorkTreeEntry::Directory { empty: true }) => {
                            continue
                        }
                        Ok(entry) => matches!(entry, WorkTreeEntry::Directory { .. }),
                        Err(_) => return Ok(None),
                    };
                    if name == ".git" || to.as_os_str().len() > MAX_PATH_BYTES {
                        return Ok(None);
                    }
                    // Some patterns are only for directories.
                    if is_dir {
                        fs::create_dir_all(&to).map_err(io)?;
                    }
                    others.push((path, is_dir));
                }
            }
            if others.is_empty() {
                break;
            }
            // Without `./`, a name could be read as a pattern.
            let asked: Vec<u8> = others
                .iter()
                .flat_map(|(path, _)| [b"./", &path[..], b"\0"].concat())
                .collect();
            let args = ["check-ignore", "--no-index", "-z", "--stdin"];
            let Some(ignored) = read(&args, Some(&asked))? else {
                return Ok(None);
            };
            let ignored: HashSet<_> = nul_separated(&ignored).collect();
            others.retain(|(path, _)| !ignored.contains(&[b"./", &path[..]].concat()[..]));
            for (mut path, is_dir) in others {
                if !is_dir {
                    return Ok(None);
                }
                path.push(b'/');
                level.push(path);
            }
        }
        Ok(Some(nested))
    }
}

impl Limits {
    /// Copy a file, or a directory with all in it, without what names objects
    /// elsewhere. Nothing at `from` is fine. `false` if there is a link, too
    /// much of it, or something that can't be read.
    fn copy(
        &mut self,
        root: &WorkTree,
        from: &Path,
        to: &Path,
        guard: &TransportGuard,
    ) -> Result<bool> {
        let mut todo = vec![(from.to_path_buf(), to.to_path_buf())];
        while let Some((from, to)) = todo.pop() {
            guard.check()?;
            if self.entries == 0 || to.as_os_str().len() > MAX_PATH_BYTES {
                return Ok(false);
            }
            self.entries -= 1;
            match root.entry(&from) {
                Ok(WorkTreeEntry::File { file, .. }) => {
                    let length = file.metadata().map_err(io)?.len();
                    if length > self.bytes {
                        return Ok(false);
                    }
                    self.bytes -= length;
                    copy_file(&file, length, &to, guard)?;
                }
                Ok(WorkTreeEntry::Directory { .. }) => {
                    let Ok(Some(names)) = root.list(&from, self.entries) else {
                        return Ok(false);
                    };
                    fs::create_dir_all(&to).map_err(io)?;
                    let info = from.ends_with("objects");
                    let names = names.into_iter().filter(|name| !info || name != "info");
                    todo.extend(names.map(|name| (from.join(&name), to.join(&name))));
                }
                Ok(WorkTreeEntry::Absent) => {}
                Ok(WorkTreeEntry::Link(_)) | Err(_) => return Ok(false),
            }
        }
        Ok(true)
    }
}

/// Where the metadata of the submodule at `tree` is, both relative to the clone.
/// `None` for a path that leaves the clone: an agent can write any path of the
/// host into the submodule's `.git` file.
fn submodule_metadata(root: &WorkTree, tree: &Path) -> Option<PathBuf> {
    let git = tree.join(".git");
    let mut pointer = String::new();
    match root.entry(&git).ok()? {
        WorkTreeEntry::Directory { .. } => return Some(git),
        WorkTreeEntry::File { file, .. } => file.take(4096).read_to_string(&mut pointer).ok()?,
        _ => return None,
    };
    let mut at = tree.to_path_buf();
    for part in Path::new(pointer.strip_prefix("gitdir: ")?.trim_end()).components() {
        match part {
            Component::Normal(name) => at.push(name),
            Component::CurDir => {}
            Component::ParentDir if at.pop() => {}
            _ => return None,
        }
    }
    Some(at)
}
