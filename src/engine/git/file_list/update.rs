//! Change a copy of an index instead of building a new one.
//!
//! A commit in a live checkout has to respect what `git add` respects there:
//! files outside a sparse checkout, entries that the user marked as
//! assume-unchanged, and files whose content Git would only see through a
//! filter that awman switches off, such as Git LFS. So an entry whose file has
//! the recorded size, times and inode counts as unchanged, as in Git, and keeps
//! that data for the user's next `git status`.

use super::*;
use std::collections::BTreeSet;
use std::time::{SystemTime, UNIX_EPOCH};

const INTENT_TO_ADD: u32 = 1 << 29;
const ASSUME_UNCHANGED: u32 = 1 << 15;

/// What [`FileList::update_index`] did.
pub struct Updated {
    pub left_out: Vec<LeftOut>,
    /// Whether [`FileList::index`] differs from the live index.
    pub changed: bool,
    /// The live index as it was read.
    pub live: MetadataSnapshot,
}

/// An entry's data from `git ls-files -t --debug`.
struct State {
    skip_worktree: bool,
    ctime: (u32, u32),
    mtime: (u32, u32),
    inode: u32,
    uid: u32,
    gid: u32,
    size: u32,
    flags: u32,
}

/// The repository's settings about what its file system can tell.
struct Settings {
    file_mode: bool,
    symlinks: bool,
    trust_ctime: bool,
    minimal_stat: bool,
    sparse: bool,
}

impl FileList<'_> {
    /// Make [`Self::index`] a copy of the live index, and nothing else.
    pub fn copy_live_index(&self, guard: &TransportGuard) -> Result<Updated> {
        Ok(Updated {
            left_out: Vec::new(),
            changed: false,
            live: self.copy_index(guard)?.snapshot,
        })
    }

    /// Make [`Self::index`] a copy of the live index with the work tree as it
    /// is now, as `git add -A` would. With `only`, just these literal paths and
    /// what is below them. A split index becomes a single file.
    pub fn update_index(&self, only: Option<&[String]>, guard: &TransportGuard) -> Result<Updated> {
        match self.update_index_once(only, guard) {
            Err(EngineError::WorkspaceChanged { .. }) => self.update_index_once(only, guard),
            result => result,
        }
    }

    fn update_index_once(
        &self,
        only: Option<&[String]>,
        guard: &TransportGuard,
    ) -> Result<Updated> {
        let copied = self.copy_index(guard)?;
        let states = self.states(guard)?;
        let settings = self.settings(guard)?;
        let mut left_out = Vec::new();
        let mut paths = self.list(&[], Content::Converted, &mut left_out, guard)?;
        if let Some(only) = only {
            select(only, &mut paths, &mut left_out)?;
        }

        let root = WorkTree::open(self.work_tree).map_err(io)?;
        let places = (self.work_tree, self.agent_index_dir);
        let mut removed: Vec<(&[u8], &Known)> = Vec::new();
        let mut files: Vec<Entry> = Vec::new();
        let mut links: Vec<(&[u8], Vec<u8>)> = Vec::new();
        let mut written: BTreeMap<&[u8], String> = BTreeMap::new();
        for (path, known) in &paths {
            guard.check()?;
            let state = states.get(path);
            // The user asked Git not to look at these. A file that is there
            // although the sparse checkout leaves it out has no such mark, as
            // Git takes it away: see `outside_sparse`.
            if state.is_some_and(|s| s.skip_worktree || s.flags & ASSUME_UNCHANGED != 0) {
                continue;
            }
            let named = |error: std::io::Error| {
                EngineError::Git(format!(
                    "workspace files: {}: {error}",
                    String::from_utf8_lossy(path)
                ))
            };
            let known = known.as_ref();
            let has_mode = |mode: &str| known.is_some_and(|k| k.value.starts_with(mode));
            let relative = crate::engine::git::path_from_git_bytes(path);
            match root.entry(&relative).map_err(named)? {
                WorkTreeEntry::File { file, .. } if !settings.symlinks && has_mode("120000") => {
                    let mut target = Vec::new();
                    file.take(MAX_LINK_BYTES)
                        .read_to_end(&mut target)
                        .map_err(named)?;
                    links.push((path, target));
                }
                WorkTreeEntry::File { file, executable } => {
                    let executable = executable
                        .filter(|_| settings.file_mode)
                        .unwrap_or_else(|| has_mode("100755"));
                    let mode = if executable { "100755" } else { "100644" };
                    let metadata = file.metadata().map_err(named)?;
                    let unchanged = has_mode(mode)
                        && state.is_some_and(|state| {
                            !state.may_be_stale(copied.modified)
                                && state.matches(&metadata, &settings)
                        });
                    if !unchanged {
                        let value = mode.to_owned();
                        files.push(Entry { value, path });
                    }
                }
                WorkTreeEntry::Link(target) => links.push((path, target)),
                WorkTreeEntry::Directory { empty } => {
                    let mut kind = left_out_kind(&root, &relative, known, empty).map_err(named)?;
                    match known {
                        Some(known) if !has_mode("160000") => removed.push((path, known)),
                        Some(known) => {
                            let value = submodule_entry(places, &root, &relative, known, &mut kind);
                            if known.stage != 0 || value != known.value {
                                written.insert(path, value);
                            }
                        }
                        None => {}
                    }
                    if let Some(kind) = kind {
                        let path = path.clone();
                        left_out.push(LeftOut { path, kind });
                    }
                }
                WorkTreeEntry::Absent => removed.extend(known.map(|known| (&path[..], known))),
            }
        }

        let mut outside = HashSet::new();
        if settings.sparse {
            let candidates = (removed.iter().map(|(path, _)| *path))
                .chain(files.iter().map(|file| file.path))
                .chain(links.iter().map(|(path, _)| *path))
                .chain(written.keys().copied())
                .collect();
            outside = self.outside_sparse(candidates, guard)?;
            // Whether a tracked file has changed is known only further down.
            let new = |path: &[u8]| paths[path].is_none() && outside.contains(path);
            let mut leave = |path: &[u8]| {
                let is_new = new(path);
                if is_new {
                    left_out.push(outside_item(path));
                }
                !is_new
            };
            files.retain(|file| leave(file.path));
            links.retain(|(path, _)| leave(path));
        }

        let mut stored = Vec::new();
        if !files.is_empty() {
            let files: Vec<_> = files.iter().collect();
            stored = self.convert(&files, &paths, guard)?;
        }
        self.store_links(&links, &mut stored, guard)?;
        for entry in nul_separated(&stored) {
            let (value, path) = split_entry(entry)?;
            let same = paths[path].as_ref().is_some_and(|known| {
                known.stage == 0
                    && known.value == value
                    && states
                        .get(path)
                        .is_some_and(|state| state.flags & INTENT_TO_ADD == 0)
            });
            if !same {
                written.insert(path, value);
            }
        }
        if !outside.is_empty() {
            let mut leave = |path: &[u8]| {
                let is_outside = outside.contains(path);
                if is_outside {
                    left_out.retain(|item| item.path != path);
                    left_out.push(outside_item(path));
                }
                !is_outside
            };
            removed.retain(|(path, _)| leave(path));
            written.retain(|path, _| leave(path));
        }
        let changed = !removed.is_empty() || !written.is_empty();
        if changed {
            let stale = self.stale_entries(&states, copied.modified, guard)?;
            let gone: HashSet<&[u8]> = removed.iter().map(|(path, _)| *path).collect();
            for (path, value) in &stale {
                if !gone.contains(path.as_slice()) {
                    let entry = written.entry(path.as_slice());
                    entry.or_insert_with(|| value.clone());
                }
            }
            self.apply(&removed, &written, guard)?;
        }
        Ok(Updated {
            left_out,
            changed,
            live: copied.snapshot,
        })
    }

    /// Which of these paths `git add` would leave out because the sparse
    /// checkout doesn't cover them.
    ///
    /// Git decides, in a private directory: an index with just these paths
    /// gets the marks of the sparse checkout, for an empty work tree. (There
    /// is `git sparse-checkout check-rules`, but only since Git 2.42.) If that
    /// fails, every path is left out rather than committed.
    fn outside_sparse<'p>(
        &self,
        mut candidates: BTreeSet<&'p [u8]>,
        guard: &TransportGuard,
    ) -> Result<HashSet<&'p [u8]>> {
        let rules = Path::new("info/sparse-checkout");
        let git_dir = WorkTree::open(self.agent_index_dir).map_err(io)?;
        // Without the file, Git takes everything.
        if candidates.is_empty() || git_dir.is_missing(rules).map_err(io)? {
            return Ok(HashSet::new());
        }
        let mut outside = HashSet::new();
        while !candidates.is_empty() {
            let Ok(marks) = self.sparse_marks(&candidates, guard) else {
                guard.check()?;
                break;
            };
            let before = candidates.len();
            for entry in nul_separated(&marks) {
                // `<tag> <path>`
                let Some(path) = entry.get(2..).and_then(|path| candidates.take(path)) else {
                    continue;
                };
                if entry.starts_with(b"S ") {
                    outside.insert(path);
                }
            }
            // An index can't hold both `a` and `a/b`. What is missing for that
            // reason comes next.
            if candidates.len() == before {
                break;
            }
        }
        outside.extend(candidates);
        Ok(outside)
    }

    /// `ls-files -t` for these paths, with the marks of the sparse checkout.
    fn sparse_marks(&self, paths: &BTreeSet<&[u8]>, guard: &TransportGuard) -> Result<Vec<u8>> {
        // Any Git command takes the marks away again if it finds the files, and
        // `ls-files` looks for them in the directory that it runs in.
        let scratch = Scratch::new(self.scratch_parent, true)?;
        let git = |args: &[&str], input: &[u8]| {
            let mut write = |git: &mut dyn Write| git.write_all(input);
            self.git_fed(Some(&scratch), args, Some(&mut write), guard)
        };
        let empty = git(&["hash-object", "-w", "--stdin"], b"")?;
        let empty = String::from_utf8_lossy(&empty);
        let mut entries = Vec::new();
        for path in paths {
            write_entry(&mut entries, &format!("100644 {}", empty.trim()), path);
        }
        git(&["update-index", "-z", "--index-info"], &entries)?;
        git(
            &["-c", "index.sparse=false", "sparse-checkout", "reapply"],
            b"",
        )?;
        git(&["ls-files", "-t", "-z"], b"")
    }

    /// Entries whose file may have changed without other times. Git knows them
    /// by the time of the index file, which a new file loses. So they have to
    /// be written without that data, and the next `git status` reads the files.
    fn stale_entries(
        &self,
        states: &HashMap<Vec<u8>, State>,
        index: Option<SystemTime>,
        guard: &TransportGuard,
    ) -> Result<Vec<(Vec<u8>, String)>> {
        let mut stale = Vec::new();
        for entry in nul_separated(&self.git(&["ls-files", "--stage", "-z"], None, guard)?) {
            let (fields, path) = split_entry(entry)?;
            let Some(value) = fields.strip_suffix(" 0") else {
                continue;
            };
            let is_stale = states.get(path).is_some_and(|state| {
                !state.skip_worktree
                    && state.flags & (INTENT_TO_ADD | ASSUME_UNCHANGED) == 0
                    && index.is_some_and(|index| state.mtime.0 >= time(index).0)
            });
            if is_stale && !value.starts_with("160000") {
                stale.push((path.to_vec(), value.to_owned()));
            }
        }
        Ok(stale)
    }

    fn apply(
        &self,
        removed: &[(&[u8], &Known)],
        written: &BTreeMap<&[u8], String>,
        guard: &TransportGuard,
    ) -> Result<()> {
        let mut input = Vec::new();
        for (path, known) in removed {
            let object = known.value.split(' ').nth(1).unwrap_or_default();
            write_entry(&mut input, &format!("0 {}", "0".repeat(object.len())), path);
        }
        for (path, value) in written {
            write_entry(&mut input, value, path);
        }
        let args = [
            "-c",
            "core.untrackedCache=keep",
            "update-index",
            "-z",
            "--index-info",
        ];
        self.git(&args, Some(&input), guard)?;
        // Git skips a path that it doesn't allow, and still reports success.
        let listed = self.git(&["ls-files", "--stage", "-z"], None, guard)?;
        let mut indexed = HashMap::new();
        for entry in nul_separated(&listed) {
            let (fields, path) = split_entry(entry)?;
            indexed.insert(path, fields);
        }
        let missing = written
            .iter()
            .find(|(path, value)| indexed.get(*path) != Some(&format!("{value} 0")))
            .map(|(path, _)| *path);
        let kept = removed
            .iter()
            .map(|(path, _)| *path)
            .find(|path| indexed.contains_key(path));
        match missing.or(kept) {
            Some(path) => Err(EngineError::Git(format!(
                "workspace files: Git did not update the index for {}",
                String::from_utf8_lossy(path)
            ))),
            None => Ok(()),
        }
    }

    /// Store the targets of links, and append their index entries.
    fn store_links(
        &self,
        links: &[(&[u8], Vec<u8>)],
        entries: &mut Vec<u8>,
        guard: &TransportGuard,
    ) -> Result<()> {
        if links.is_empty() {
            return Ok(());
        }
        let scratch = tempfile::Builder::new()
            .prefix("awman-links-")
            .tempdir_in(self.scratch_parent)
            .map_err(io)?;
        let mut names = String::new();
        for (number, (_, target)) in links.iter().enumerate() {
            let file = scratch.path().join(number.to_string());
            fs::write(&file, target).map_err(io)?;
            names.push_str(&format!("{}\n", plain(&file).display()));
        }
        let args = ["hash-object", "-w", "--no-filters", "--stdin-paths"];
        let objects = self.git(&args, Some(names.as_bytes()), guard)?;
        let objects = String::from_utf8_lossy(&objects);
        if objects.lines().count() != links.len() {
            return Err(EngineError::Git(
                "workspace files: git hash-object did not answer for every link".into(),
            ));
        }
        for (object, (path, _)) in objects.lines().zip(links) {
            write_entry(entries, &format!("120000 {object}"), path);
        }
        Ok(())
    }

    /// The flags and file data of every merged entry.
    fn states(&self, guard: &TransportGuard) -> Result<HashMap<Vec<u8>, State>> {
        let args = ["ls-files", "-t", "--stage", "--debug", "-z"];
        let output = self.git(&args, None, guard)?;
        let unreadable = || EngineError::Git("unreadable index entry data".into());
        // `<tag> <mode> <object> <stage>\t<path>\0`, and then five lines.
        let mut states = HashMap::new();
        let mut rest = &output[..];
        while let Some(end) = rest.iter().position(|byte| *byte == 0) {
            let (fields, path) = split_entry(&rest[..end])?;
            rest = &rest[end + 1..];
            let newline = |(at, byte): (usize, &u8)| (*byte == b'\n').then_some(at + 1);
            let lines = rest.iter().enumerate().filter_map(newline).nth(4);
            let (data, after) = rest.split_at(lines.ok_or_else(unreadable)?);
            rest = after;
            if fields.ends_with(" 0") {
                let skip_worktree = fields.starts_with("S ");
                let state = State::parse(data, skip_worktree).ok_or_else(unreadable)?;
                states.insert(path.to_vec(), state);
            }
        }
        Ok(states)
    }

    fn settings(&self, guard: &TransportGuard) -> Result<Settings> {
        let mut settings = Settings {
            file_mode: true,
            symlinks: true,
            trust_ctime: true,
            minimal_stat: false,
            sparse: false,
        };
        // The last value counts, and one without `=` is true.
        for item in nul_separated(&self.git(&["config", "--list", "-z"], None, guard)?) {
            let item = String::from_utf8_lossy(item).to_ascii_lowercase();
            let (key, value) = item.split_once('\n').unwrap_or((&item, "true"));
            let on = !matches!(value, "false" | "no" | "off" | "0" | "");
            match key {
                "core.filemode" => settings.file_mode = on,
                "core.symlinks" => settings.symlinks = on,
                "core.trustctime" => settings.trust_ctime = on,
                "core.sparsecheckout" => settings.sparse = on,
                "core.checkstat" => settings.minimal_stat = value == "minimal",
                _ => {}
            }
        }
        Ok(settings)
    }
}

fn outside_item(path: &[u8]) -> LeftOut {
    LeftOut {
        path: path.to_vec(),
        kind: LeftOutKind::OutsideSparse,
    }
}

/// Far above what a link's target can have.
const MAX_LINK_BYTES: u64 = 1 << 20;

/// Keep only what is at or below one of the paths in `only`.
fn select(
    only: &[String],
    paths: &mut BTreeMap<Vec<u8>, Option<Known>>,
    left_out: &mut Vec<LeftOut>,
) -> Result<()> {
    let below = |path: &[u8], selected: &str| {
        path.strip_prefix(selected.trim_end_matches('/').as_bytes())
            .is_some_and(|rest| rest.is_empty() || rest.starts_with(b"/"))
    };
    for selected in only {
        let mut listed = paths.keys().chain(left_out.iter().map(|item| &item.path));
        if !listed.any(|path| below(path, selected)) {
            return Err(EngineError::Git(format!(
                "git add failed: pathspec '{selected}' did not match any files"
            )));
        }
    }
    let selected = |path: &[u8]| only.iter().any(|selected| below(path, selected));
    paths.retain(|path, _| selected(path));
    left_out.retain(|item| selected(&item.path));
    Ok(())
}

impl State {
    /// `ctime: 1:2 mtime: 1:2 dev: 1 ino: 1 uid: 1 gid: 1 size: 1 flags: ff`
    fn parse(data: &[u8], skip_worktree: bool) -> Option<Self> {
        let data = std::str::from_utf8(data).ok()?;
        let words: Vec<&str> = data
            .split(|c: char| c == ':' || c.is_whitespace())
            .filter(|word| !word.is_empty())
            .collect();
        let after = |name: &str, offset: usize| {
            let at = words.iter().position(|word| *word == name)?;
            words.get(at + offset).copied()
        };
        let number = |name, offset| after(name, offset)?.parse::<u32>().ok();
        Some(Self {
            skip_worktree,
            ctime: (number("ctime", 1)?, number("ctime", 2)?),
            mtime: (number("mtime", 1)?, number("mtime", 2)?),
            inode: number("ino", 1)?,
            uid: number("uid", 1)?,
            gid: number("gid", 1)?,
            size: number("size", 1)?,
            flags: u32::from_str_radix(after("flags", 1)?, 16).ok()?,
        })
    }

    /// Whether the file could have changed after Git recorded it, and still
    /// have the recorded times: they are not older than the index.
    fn may_be_stale(&self, index: Option<SystemTime>) -> bool {
        let Some(index) = index.map(time) else {
            return true;
        };
        // Some Git versions record whole seconds.
        if self.mtime.1 == 0 {
            self.mtime.0 >= index.0
        } else {
            self.mtime >= index
        }
    }

    fn matches(&self, file: &fs::Metadata, settings: &Settings) -> bool {
        let same_time = |recorded: (u32, u32), found: (u32, u32)| {
            recorded.0 == found.0 && (recorded.1 == 0 || recorded.1 == found.1)
        };
        // An entry without data, and one that Git marked as unsure, has size 0.
        self.size != 0
            && self.flags & INTENT_TO_ADD == 0
            && self.size == file.len() as u32
            && file
                .modified()
                .is_ok_and(|m| same_time(self.mtime, time(m)))
            && self.same_inode(file, settings, same_time)
    }

    #[cfg(unix)]
    fn same_inode(
        &self,
        file: &fs::Metadata,
        settings: &Settings,
        same_time: impl Fn((u32, u32), (u32, u32)) -> bool,
    ) -> bool {
        use std::os::unix::fs::MetadataExt;
        settings.minimal_stat
            || (self.inode == file.ino() as u32
                && self.uid == file.uid()
                && self.gid == file.gid()
                && (!settings.trust_ctime
                    || same_time(self.ctime, (file.ctime() as u32, file.ctime_nsec() as u32))))
    }

    /// Git for Windows records no inode or owner.
    #[cfg(not(unix))]
    fn same_inode(
        &self,
        _: &fs::Metadata,
        _: &Settings,
        _: impl Fn((u32, u32), (u32, u32)) -> bool,
    ) -> bool {
        true
    }
}

/// Seconds and nanoseconds, as an index holds them.
fn time(time: SystemTime) -> (u32, u32) {
    let since = time.duration_since(UNIX_EPOCH).unwrap_or_default();
    (since.as_secs() as u32, since.subsec_nanos())
}
