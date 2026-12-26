//! Build a Git index from a list of files that awman reads itself.
//!
//! The work tree can change at any time. Git commands
//! that compare or add work tree files, such as `add`, `status` and `commit`,
//! start another Git inside each nested repository, and that one obeys the
//! nested repository's own configuration. So here Git only lists paths and
//! handles objects. awman reads the files, without following links, and host
//! Git never runs in a nested repository.
//!
//! Workspace snapshots and commits of leftover files build a new index with
//! [`FileList::build_index`]. Commits in a user's own checkout or a session
//! worktree change a copy of the index with [`FileList::update_index`]. No
//! private Git directory is needed: [`FileList`] says where everything is.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::time::Duration;

use super::nested_head::nested_head;
use super::transport::{StdinWriter, TransportGuard};
use crate::data::fs::git_metadata::MetadataSnapshot;
use crate::data::fs::work_tree::{WorkTree, WorkTreeEntry};
use crate::engine::error::EngineError;

mod update;
pub(super) use update::Updated;

type Result<T> = std::result::Result<T, EngineError>;

/// Makes a Git command, without its subcommand.
pub(super) type StartGit<'a> = Box<dyn Fn(&TransportGuard) -> Result<Command> + 'a>;

/// A limit on the size, far above what a real index needs.
const MAX_INDEX_BYTES: u64 = 256 << 20;

const ATTRIBUTES: &[u8] = b".gitattributes";

/// Git ignores an attributes file above this size.
const MAX_ATTRIBUTES_BYTES: u64 = 100 << 20;

/// Listing reads no file but ignore rules, so it is quick
/// unless an ignore file is a FIFO.
pub(super) const LISTING_TIMEOUT: Duration = Duration::from_secs(60);

/// Something in the work tree that the new index doesn't hold.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct LeftOut {
    pub path: Vec<u8>,
    pub kind: LeftOutKind,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum LeftOutKind {
    /// A checked-out submodule. A commit gets what is checked out in it, a
    /// snapshot what the agent's index has. Nobody looked for other work
    /// inside. `unread` says why its commit is not known: then the index's
    /// stays.
    Submodule { unread: Option<&'static str> },
    /// A submodule in a merge conflict. Without a readable commit, the index
    /// gets the one that this side has for it; without that, the other side's.
    UnmergedSubmodule { unread: Option<&'static str> },
    /// A submodule in a merge conflict whose directory is gone: the index gets
    /// no entry for it, as for a deleted file.
    UnmergedSubmoduleGone,
    /// A repository that the outer one doesn't know, listed as `path/`.
    NestedRepository,
    /// A repository where the outer one expects a file.
    RepositoryInsteadOfFile,
    /// Files where the index has a submodule, but there is no repository.
    FilesWithoutSubmodule,
    /// A change outside the area of a sparse checkout.
    OutsideSparse,
}

/// How a file's bytes become a blob.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Content {
    /// Byte for byte.
    Raw,
    /// As `git add` does it: line endings, encoding and keywords follow the
    /// `.gitattributes` files. A file whose bytes equal its blob in the
    /// agent's index is unchanged, whatever the attributes say.
    Converted,
}

/// One work tree, and where its new index is built.
pub(super) struct FileList<'a> {
    /// Only read through [`WorkTree`], and listed by Git.
    pub work_tree: &'a Path,
    /// The agent's Git directory, a linked worktree's own: it has the `index`,
    /// the index's shared part, and the repositories of submodules.
    pub agent_index_dir: &'a Path,
    /// The index to build. Never the agent's own; replaced if it exists.
    pub index: PathBuf,
    /// Where a temporary directory may be made: not in the work tree, and
    /// nowhere else that a session writes to.
    pub scratch_parent: &'a Path,
    /// Starts a Git command for the repository, with `index` as its index and
    /// `work_tree` as its work tree. It has to switch off every program that
    /// the repository's configuration could name.
    pub command: StartGit<'a>,
    /// Listing the work tree may take this long, but never longer than the
    /// guard allows.
    pub listing_timeout: Duration,
    /// An error here stops the build; otherwise the item is in its result.
    pub accept: fn(&LeftOut) -> Result<()>,
}

/// What the agent's index has for a path.
struct Known {
    /// `<mode> <object>`.
    value: String,
    stage: u8,
}

/// Every entry of the agent's index, with its path.
type Tracked = Vec<(Vec<u8>, Known)>;

impl Known {
    /// `<mode> <object> <stage>`
    fn parse(fields: &str) -> Result<Self> {
        fields
            .rsplit_once(' ')
            .and_then(|(value, stage)| {
                Some(Self {
                    value: value.to_owned(),
                    stage: stage.parse().ok()?,
                })
            })
            .ok_or_else(|| EngineError::Git("unreadable index entry".into()))
    }
}

/// An entry of the new index.
struct Entry<'p> {
    /// `<mode> <object>`.
    value: String,
    path: &'p [u8],
}

/// The agent's index when it was copied.
struct CopiedIndex {
    snapshot: MetadataSnapshot,
    modified: Option<std::time::SystemTime>,
}

/// A private work tree with an index of its own.
struct Scratch {
    dir: tempfile::TempDir,
    /// Whether Git also keeps new objects in here, and runs in the private work
    /// tree. That needs a command with an absolute `GIT_DIR`.
    separate: bool,
}

impl Scratch {
    fn new(parent: &Path, separate: bool) -> Result<Self> {
        let dir = tempfile::Builder::new()
            .prefix("awman-files-")
            .tempdir_in(parent)
            .map_err(io)?;
        let scratch = Self { dir, separate };
        fs::create_dir(scratch.tree()).map_err(io)?;
        fs::create_dir(scratch.objects()).map_err(io)?;
        Ok(scratch)
    }
    fn tree(&self) -> PathBuf {
        self.dir.path().join("tree")
    }
    fn index(&self) -> PathBuf {
        self.dir.path().join("index")
    }
    fn objects(&self) -> PathBuf {
        self.dir.path().join("objects")
    }
}

impl FileList<'_> {
    /// Make [`Self::index`] hold the work tree as it is now: every tracked and
    /// untracked file that Git doesn't ignore. Return what could not go in.
    ///
    /// `placed` are paths, relative to the root, that stay as `HEAD` has them.
    pub fn build_index(
        &self,
        placed: &[String],
        content: Content,
        guard: &TransportGuard,
    ) -> Result<Vec<LeftOut>> {
        // A command may be running, so one badly timed change is no surprise.
        match self.build_index_once(placed, content, guard) {
            Err(EngineError::WorkspaceChanged { .. }) => {
                self.build_index_once(placed, content, guard)
            }
            result => result,
        }
    }

    /// Commit the index on top of `head`, which `HEAD` has to resolve to, and
    /// move `HEAD` or its branch there. `None` if there is nothing to commit.
    /// `identity` are `-c key=value` arguments; without them, the repository's
    /// configuration decides. No hook, editor or signing program runs.
    pub fn commit_index(
        &self,
        head: &str,
        message: &str,
        identity: &[String],
        guard: &TransportGuard,
    ) -> Result<Option<String>> {
        let tree = self.text(&["write-tree"], guard)?;
        if tree
            == self.text(
                &["rev-parse", "--verify", &format!("{head}^{{tree}}")],
                guard,
            )?
        {
            return Ok(None);
        }
        let mut args: Vec<&str> = identity.iter().map(String::as_str).collect();
        args.extend(["commit-tree", &tree, "-p", head, "-m", message]);
        let commit = self.text(&args, guard)?;
        let subject = message.lines().next().unwrap_or_default();
        let log = format!("commit: {subject}");
        let mut args: Vec<&str> = identity.iter().map(String::as_str).collect();
        args.extend(["update-ref", "-m", &log, "HEAD", &commit, head]);
        self.git(&args, None, guard)?;
        Ok(Some(commit))
    }

    fn build_index_once(
        &self,
        placed: &[String],
        content: Content,
        guard: &TransportGuard,
    ) -> Result<Vec<LeftOut>> {
        let mut left_out = Vec::new();
        self.copy_index(guard)?;
        let tracked = self.tracked(guard)?;
        let paths = self.list(tracked, placed, content, &mut left_out, guard)?;
        self.remove_index()?;
        let entries = self.store_files(&paths, content, &mut left_out, guard)?;
        let mut input = Vec::new();
        for entry in &entries {
            write_entry(&mut input, &entry.value, entry.path);
        }
        if !placed.is_empty() {
            let mut args = vec!["--literal-pathspecs", "ls-tree", "-r", "-z", "HEAD", "--"];
            args.extend(placed.iter().map(String::as_str));
            input.extend_from_slice(&self.git(&args, None, guard)?);
        }
        self.write_index(&input, guard)?;
        if content == Content::Converted {
            let changed: Vec<_> = entries
                .iter()
                .filter(|entry| {
                    let unchanged = |known: &Known| known.stage == 0 && known.value == entry.value;
                    entry.value.starts_with("100")
                        && !paths[entry.path].as_ref().is_some_and(unchanged)
                })
                .collect();
            if !changed.is_empty() {
                let converted = self.convert(&changed, &paths, &HashMap::new(), guard)?;
                self.git(
                    &["update-index", "-z", "--index-info"],
                    Some(&converted),
                    guard,
                )?;
            }
        }
        Ok(left_out)
    }

    /// Fill the empty index, and make sure that it took every entry.
    fn write_index(&self, entries: &[u8], guard: &TransportGuard) -> Result<()> {
        let paths = nul_separated(entries)
            .map(|entry| Ok(split_entry(entry)?.1))
            .collect::<Result<HashSet<_>>>()?;
        for path in &paths {
            // Read as a file first, and then as a directory.
            if parents(path).any(|parent| paths.contains(parent)) {
                return Err(changed(path));
            }
        }
        self.git(
            &["update-index", "-z", "--index-info"],
            Some(entries),
            guard,
        )?;
        // See `refused_path`; another example is `git~1`.
        let indexed = self.git(&["ls-files", "-z"], None, guard)?;
        let indexed: HashSet<_> = nul_separated(&indexed).collect();
        if let Some(path) = paths.difference(&indexed).next() {
            return Err(EngineError::Git(format!(
                "workspace files: Git can't hold the path {}",
                String::from_utf8_lossy(path)
            )));
        }
        Ok(())
    }

    /// The entries of [`Self::index`], a copy of the agent's index. Flags are
    /// left out, as they could hide changes.
    fn tracked(&self, guard: &TransportGuard) -> Result<Tracked> {
        let guard = &self.listing_guard(guard);
        nul_separated(&self.git(&["ls-files", "--stage", "-z"], None, guard)?)
            .map(|entry| {
                let (fields, path) = split_entry(entry)?;
                Ok((path.to_vec(), Known::parse(&fields)?))
            })
            .collect()
    }

    fn listing_guard(&self, guard: &TransportGuard) -> TransportGuard {
        TransportGuard {
            timeout: guard.timeout.min(self.listing_timeout),
            ..guard.clone()
        }
    }

    /// Every path that belongs in the index, with what the agent's index has
    /// for it: a file that was added despite an ignore rule is `tracked` only.
    fn list(
        &self,
        tracked: Tracked,
        placed: &[String],
        content: Content,
        left_out: &mut Vec<LeftOut>,
        guard: &TransportGuard,
    ) -> Result<BTreeMap<Vec<u8>, Option<Known>>> {
        let untracked = self.git(
            &["ls-files", "-z", "--others", "--exclude-standard"],
            None,
            &self.listing_guard(guard),
        )?;
        let mut paths = BTreeMap::new();
        for path in nul_separated(&untracked) {
            // Git names a repository inside the work tree as one directory.
            // Its files can't be in the index, and must not be missing silently.
            if path.ends_with(b"/") {
                let item = LeftOut {
                    path: path.to_vec(),
                    kind: LeftOutKind::NestedRepository,
                };
                (self.accept)(&item)?;
                left_out.push(item);
            } else {
                paths.insert(path.to_vec(), None);
            }
        }
        for (path, known) in tracked {
            // In a conflict, a commit goes on from this side, not from theirs.
            let ours = |known: &Option<Known>| known.as_ref().is_some_and(|k| k.stage == 2);
            let is_theirs = known.stage == 3 && content == Content::Converted;
            if is_theirs && paths.get(&path).is_some_and(ours) {
                continue;
            }
            paths.insert(path, Some(known));
        }
        paths.retain(|path, _| {
            !placed.iter().any(|placed| {
                path.strip_prefix(placed.as_bytes())
                    .is_some_and(|rest| rest.is_empty() || rest.starts_with(b"/"))
            })
        });
        Ok(paths)
    }

    fn remove_index(&self) -> Result<()> {
        if self.index.exists() {
            fs::remove_file(&self.index).map_err(io)?;
        }
        Ok(())
    }

    /// Copy the agent's index, and the shared part that a split index names.
    /// The index comes first: a new pair can be written at any moment,
    /// and Git keeps the shared part of the old one.
    fn copy_index(&self, guard: &TransportGuard) -> Result<CopiedIndex> {
        let source = WorkTree::open(self.agent_index_dir).map_err(io)?;
        let mut modified = None;
        let mut copy = |name: &str, target: &Path| -> Result<Vec<u8>> {
            guard.check()?;
            let mut bytes = Vec::new();
            match source.entry(Path::new(name)).map_err(io)? {
                WorkTreeEntry::File { file, .. } => {
                    let metadata = file.metadata().map_err(io)?;
                    modified = modified.or(metadata.modified().ok());
                    let length = metadata.len();
                    if length > MAX_INDEX_BYTES {
                        return Err(EngineError::Git(format!(
                            "workspace files: the Git index file {name} is too large"
                        )));
                    }
                    file.take(length).read_to_end(&mut bytes).map_err(io)?;
                    write_new(target, &bytes, metadata.modified().ok()).map_err(io)?;
                }
                WorkTreeEntry::Absent if name == "index" => {}
                _ => {
                    return Err(EngineError::Git(format!(
                        "workspace files: the Git index file {name} is not a file"
                    )))
                }
            }
            Ok(bytes)
        };
        self.remove_index()?;
        // The `link` extension: its name, its length, and the shared part's ID.
        let index = copy("index", &self.index)?;
        let named = index.windows(4).enumerate();
        for (at, _) in named.filter(|(_, name)| name == b"link") {
            for length in [20, 32] {
                let Some(id) = index.get(at + 8..at + 8 + length) else {
                    continue;
                };
                let id: String = id.iter().map(|byte| format!("{byte:02x}")).collect();
                let name = format!("sharedindex.{id}");
                if self.agent_index_dir.join(&name).is_file() {
                    copy(&name, &self.index.with_file_name(&name))?;
                }
            }
        }
        let snapshot = match modified {
            Some(_) => MetadataSnapshot::of_bytes(&index),
            None => MetadataSnapshot::absent(),
        };
        Ok(CopiedIndex { snapshot, modified })
    }

    /// Store what is at each path now, all through one Git process, and return
    /// the index entries. A path with nothing that Git can track counts as
    /// deleted, also when it is a FIFO or a device.
    fn store_files<'p>(
        &self,
        paths: &'p BTreeMap<Vec<u8>, Option<Known>>,
        content: Content,
        left_out: &mut Vec<LeftOut>,
        guard: &TransportGuard,
    ) -> Result<Vec<Entry<'p>>> {
        let root = WorkTree::open(self.work_tree).map_err(io)?;
        let accept = self.accept;
        let places = (self.work_tree, self.agent_index_dir);
        let mut entries: Vec<Entry> = Vec::new();
        let mut stored: Vec<(&str, &[u8])> = Vec::new();
        let mut failure = None;
        let mut write = |git: &mut dyn Write| {
            for (path, known) in paths {
                let named = |error: std::io::Error| {
                    let path = String::from_utf8_lossy(path);
                    std::io::Error::new(error.kind(), format!("{path}: {error}"))
                };
                let relative = super::path_from_git_bytes(path);
                let has_mode =
                    |mode: &str| known.as_ref().is_some_and(|k| k.value.starts_with(mode));
                match root.entry(&relative).map_err(named)? {
                    WorkTreeEntry::File { file, executable } => {
                        let mode = if executable.unwrap_or_else(|| has_mode("100755")) {
                            "100755"
                        } else {
                            "100644"
                        };
                        let length = file.metadata().map_err(named)?.len();
                        write!(git, "blob\nmark :1\ndata {length}\n")?;
                        if std::io::copy(&mut file.take(length), git)? != length {
                            failure = Some(changed(path));
                            return Err(std::io::Error::other("the file became shorter"));
                        }
                        stored.push((mode, path));
                    }
                    WorkTreeEntry::Link(target) => {
                        write!(git, "blob\nmark :1\ndata {}\n", target.len())?;
                        git.write_all(&target)?;
                        stored.push(("120000", path));
                    }
                    WorkTreeEntry::Directory { empty } => {
                        let mut kind = left_out_kind(&root, &relative, known.as_ref(), empty)
                            .map_err(named)?;
                        if let Some(known) = known.as_ref().filter(|_| has_mode("160000")) {
                            let value = match content {
                                Content::Raw => known.value.clone(),
                                Content::Converted => {
                                    submodule_entry(places, &root, &relative, known, &mut kind)
                                }
                            };
                            entries.push(Entry { value, path });
                        }
                        if let Some(kind) = kind {
                            let path = path.clone();
                            let item = LeftOut { path, kind };
                            if let Err(error) = accept(&item) {
                                failure = Some(error);
                                return Err(std::io::Error::other("not accepted"));
                            }
                            left_out.push(item);
                        }
                        continue;
                    }
                    WorkTreeEntry::Absent => continue,
                }
                git.write_all(b"\nget-mark :1\n")?;
            }
            git.write_all(b"done\n")
        };
        let args = ["fast-import", "--quiet", "--done"];
        let objects = self.git_fed(None, &args, Some(&mut write), guard);
        if let Some(failure) = failure {
            return Err(failure);
        }
        let objects = objects?;
        let objects = String::from_utf8_lossy(&objects);
        if objects.lines().count() != stored.len() {
            return Err(EngineError::Git(
                "workspace files: git fast-import did not answer for every file".into(),
            ));
        }
        for (object, (mode, path)) in objects.lines().zip(stored) {
            let value = format!("{mode} {object}");
            entries.push(Entry { value, path });
        }
        Ok(entries)
    }

    /// The index entries of `files` with Git's own content conversion. Git
    /// reads them by path, so it gets private copies that awman wrote, and
    /// nothing else: no link and no repository.
    ///
    /// `sparse_attributes` are the entries of `.gitattributes` files that a
    /// sparse checkout leaves out. Git reads them from its index then.
    fn convert(
        &self,
        files: &[&Entry<'_>],
        paths: &BTreeMap<Vec<u8>, Option<Known>>,
        sparse_attributes: &HashMap<Vec<u8>, String>,
        guard: &TransportGuard,
    ) -> Result<Vec<u8>> {
        let scratch = Scratch::new(self.scratch_parent, false)?;
        let root = WorkTree::open(self.work_tree).map_err(io)?;
        let mut directories = HashSet::new();
        let (mut old, mut names) = (Vec::new(), Vec::new());
        for file in files {
            for directory in parents(file.path).chain([&b""[..]]) {
                if directories.insert(directory) {
                    let mut name = directory.to_vec();
                    if !name.is_empty() {
                        name.push(b'/');
                    }
                    name.extend_from_slice(ATTRIBUTES);
                    if let Some(value) = sparse_attributes.get(&name) {
                        write_entry(&mut old, value, &name);
                    }
                    let path = super::path_from_git_bytes(&name);
                    if let WorkTreeEntry::File { file, .. } = root.entry(&path).map_err(io)? {
                        if file.metadata().map_err(io)?.len() <= MAX_ATTRIBUTES_BYTES {
                            write_copy(file, &scratch.tree(), &path, guard)?;
                        }
                    }
                }
            }
        }
        // Git leaves the line endings of a file alone if its old blob already
        // had CRLF, so it has to know the old blob.
        for file in files {
            let path = super::path_from_git_bytes(file.path);
            let WorkTreeEntry::File { file: bytes, .. } = root.entry(&path).map_err(io)? else {
                return Err(changed(file.path));
            };
            write_copy(bytes, &scratch.tree(), &path, guard)?;
            let known = paths[file.path].as_ref();
            if let Some(known) = known.filter(|known| known.value.starts_with("100")) {
                write_entry(&mut old, &known.value, file.path);
            }
            names.extend_from_slice(file.path);
            names.push(0);
        }
        let git = |args: &[&str], input: &[u8]| {
            let mut write = |git: &mut dyn Write| git.write_all(input);
            self.git_fed(Some(&scratch), args, Some(&mut write), guard)
        };
        if !old.is_empty() {
            git(&["update-index", "-z", "--index-info"], &old)?;
        }
        git(&["update-index", "--add", "-z", "--stdin"], &names)?;
        let listed = git(&["ls-files", "--stage", "-z"], b"")?;
        let mut objects = HashMap::new();
        for entry in nul_separated(&listed) {
            let (fields, path) = split_entry(entry)?;
            let object = fields.split(' ').nth(1).unwrap_or_default().to_owned();
            objects.insert(path, object);
        }
        let mut entries = Vec::new();
        for file in files {
            let object = objects
                .get(file.path)
                .ok_or_else(|| refused_path(file.path, paths[file.path].is_some()))?;
            // The mode is what awman saw, not that of its copy.
            let mode = &file.value[.."100644".len()];
            write_entry(&mut entries, &format!("{mode} {object}"), file.path);
        }
        Ok(entries)
    }

    /// Run Git on [`Self::index`] and return its output.
    pub fn git(
        &self,
        args: &[&str],
        input: Option<&[u8]>,
        guard: &TransportGuard,
    ) -> Result<Vec<u8>> {
        match input {
            Some(bytes) => self.git_fed(
                None,
                args,
                Some(&mut |git: &mut dyn Write| git.write_all(bytes)),
                guard,
            ),
            None => self.git_fed(None, args, None, guard),
        }
    }

    /// As [`Self::git`], for a command that prints one line.
    pub fn text(&self, args: &[&str], guard: &TransportGuard) -> Result<String> {
        let output = self.git(args, None, guard)?;
        Ok(String::from_utf8_lossy(&output).trim().into())
    }

    fn git_fed(
        &self,
        scratch: Option<&Scratch>,
        args: &[&str],
        input: Option<StdinWriter<'_>>,
        guard: &TransportGuard,
    ) -> Result<Vec<u8>> {
        let mut command = (self.command)(guard)?;
        if let Some(scratch) = scratch {
            // The variable takes precedence over any `core.worktree` setting.
            command
                .env("GIT_WORK_TREE", plain(&scratch.tree()))
                .env("GIT_INDEX_FILE", plain(&scratch.index()));
            if scratch.separate {
                command
                    .env("GIT_OBJECT_DIRECTORY", plain(&scratch.objects()))
                    .current_dir(plain(&scratch.tree()));
            }
        }
        command.args(["-c", "core.untrackedCache=false"]).args(args);
        let output = guard.output_with_input(&mut command, input)?;
        // The subcommand comes after any `-c key=value` and `--option`.
        let mut names = args
            .iter()
            .filter(|arg| !arg.starts_with('-') && !arg.contains('='));
        checked(names.next().unwrap_or(&""), output)
    }
}

/// Why a directory at a listed path has something that the index can't hold.
/// The files of an ordinary directory have paths of their own. Git doesn't list
/// those of a repository, nor those where the index has a submodule.
fn left_out_kind(
    root: &WorkTree,
    path: &Path,
    known: Option<&Known>,
    empty: bool,
) -> std::io::Result<Option<LeftOutKind>> {
    let submodule = known.filter(|known| known.value.starts_with("160000"));
    if submodule.is_some_and(|known| known.stage != 0) {
        return Ok(Some(LeftOutKind::UnmergedSubmodule { unread: None }));
    }
    let repository = !empty && !matches!(root.entry(&path.join(".git"))?, WorkTreeEntry::Absent);
    Ok(match (submodule.is_some(), repository) {
        (true, true) => Some(LeftOutKind::Submodule { unread: None }),
        (true, false) if !empty => Some(LeftOutKind::FilesWithoutSubmodule),
        (false, true) => Some(LeftOutKind::RepositoryInsteadOfFile),
        _ => None,
    })
}

/// The entry of the submodule at `path`: the commit that is checked out in it.
/// If that can't be read, the known one, and `kind` says why.
fn submodule_entry(
    (work_tree, git_dir): (&Path, &Path),
    root: &WorkTree,
    path: &Path,
    known: &Known,
    kind: &mut Option<LeftOutKind>,
) -> String {
    let Some(LeftOutKind::Submodule { unread } | LeftOutKind::UnmergedSubmodule { unread }) = kind
    else {
        return known.value.clone();
    };
    let digits = known.value.len() - "160000 ".len();
    match nested_head(work_tree, root, git_dir, path, digits) {
        Ok(commit) => format!("160000 {commit}"),
        Err(reason) => {
            *unread = Some(reason);
            known.value.clone()
        }
    }
}

/// Copy an open file of the work tree to the same place in a private tree.
pub(super) fn write_copy(
    file: fs::File,
    tree: &Path,
    path: &Path,
    guard: &TransportGuard,
) -> Result<()> {
    let length = file.metadata().map_err(io)?.len();
    // Not through a link that someone has put there.
    let tree = WorkTree::open(&tree.canonicalize().map_err(io)?).map_err(io)?;
    let above = path.parent().unwrap_or(Path::new(""));
    let mut target = tree
        .create_directories(above)
        .and_then(|()| tree.remove_file(path))
        .or_else(|error| match error.kind() {
            std::io::ErrorKind::NotFound => Ok(()),
            _ => Err(error),
        })
        .and_then(|()| tree.create_file(path))
        .map_err(io)?;
    let mut rest = file.take(length);
    while rest.limit() > 0 {
        guard.check()?;
        if std::io::copy(&mut (&mut rest).take(1 << 20), &mut target).map_err(io)? == 0 {
            return Err(changed(path.to_string_lossy().as_bytes()));
        }
    }
    Ok(())
}

/// Write a file that is only awman's in place of what is there. A link there is
/// not followed.
pub(super) fn write_new(
    path: &Path,
    bytes: &[u8],
    modified: Option<std::time::SystemTime>,
) -> std::io::Result<()> {
    match fs::remove_file(path) {
        Err(error) if error.kind() != std::io::ErrorKind::NotFound => return Err(error),
        _ => {}
    }
    let mut file = fs::File::create_new(path)?;
    file.write_all(bytes)?;
    modified.map_or(Ok(()), |modified| file.set_modified(modified))
}

/// The directories above a path, without the root.
pub(super) fn parents(path: &[u8]) -> impl Iterator<Item = &[u8]> {
    (0..path.len())
        .filter(|end| path[*end] == b'/')
        .map(|end| &path[..end])
}

/// Git for Windows doesn't accept the `\\?\` prefix of a canonical path.
pub(super) fn plain(path: &Path) -> PathBuf {
    match path.to_str().and_then(without_verbatim_prefix) {
        Some(plain) if cfg!(windows) => plain.into(),
        _ => path.into(),
    }
}

/// `C:\dir` for `\\?\C:\dir`, and `\\server\share` for `\\?\UNC\server\share`.
fn without_verbatim_prefix(path: &str) -> Option<String> {
    let path = path.strip_prefix(r"\\?\")?;
    Some(match path.strip_prefix(r"UNC\") {
        Some(share) => format!(r"\\{share}"),
        None => path.to_owned(),
    })
}

pub(super) fn checked(what: &str, output: Output) -> Result<Vec<u8>> {
    if !output.status.success() {
        return Err(EngineError::Git(format!(
            "workspace files: git {what} failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        )));
    }
    Ok(output.stdout)
}

/// Split an entry of `ls-files --stage` or `ls-tree` into the fields before
/// the tab and the path.
pub(super) fn split_entry(entry: &[u8]) -> Result<(String, &[u8])> {
    let tab = entry.iter().position(|byte| *byte == b'\t');
    let tab = tab.ok_or_else(|| EngineError::Git("unreadable index entry".into()))?;
    let fields = String::from_utf8_lossy(&entry[..tab]).into_owned();
    Ok((fields, &entry[tab + 1..]))
}

fn write_entry(entries: &mut Vec<u8>, value: &str, path: &[u8]) {
    entries.extend_from_slice(value.as_bytes());
    entries.push(b'\t');
    entries.extend_from_slice(path);
    entries.push(0);
}

pub(super) fn nul_separated(output: &[u8]) -> impl Iterator<Item = &[u8]> {
    output
        .split(|byte| *byte == 0)
        .filter(|item| !item.is_empty())
}

/// Git skips a path that it doesn't allow, such as one below `.git`, and still
/// reports success. With an index entry for one, each commit would fail, so say
/// how to remove the entry.
fn refused_path(path: &[u8], in_index: bool) -> EngineError {
    let shown = super::nested::display(path);
    let advice = match in_index {
        true => format!(
            "The Git index has an entry for it; remove that with `git rm --cached -f -- \
             '{shown}'`, which keeps the file"
        ),
        false => "Move it, rename it or let Git ignore it".to_owned(),
    };
    EngineError::Git(format!(
        "workspace files: Git doesn't accept the path {shown} and did not store it. {advice}, \
         then retry"
    ))
}

fn changed(path: &[u8]) -> EngineError {
    EngineError::WorkspaceChanged {
        path: String::from_utf8_lossy(path).into_owned(),
    }
}

fn io(error: std::io::Error) -> EngineError {
    EngineError::Git(format!("workspace files: {error}"))
}

#[cfg(test)]
mod tests {
    use super::without_verbatim_prefix as plain;

    #[test]
    fn a_canonical_windows_path_gets_the_form_that_git_accepts() {
        assert_eq!(plain(r"\\?\C:\a b\c").unwrap(), r"C:\a b\c");
        assert_eq!(plain(r"\\?\UNC\host\share\c").unwrap(), r"\\host\share\c");
        assert_eq!(plain(r"C:\a"), None);
        assert_eq!(plain("/a/b"), None);
    }
}
