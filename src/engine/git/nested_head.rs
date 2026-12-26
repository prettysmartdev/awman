//! Which commit a nested repository has checked out, without running Git.
//!
//! Git would read the nested repository's own configuration, which an agent
//! can write. So awman reads the few plain files that say it: never through a
//! link, with a limit on each size, and only in the work tree or below
//! `modules/` in the outer repository's Git directory, where Git keeps the
//! repositories of submodules. Any other layout counts as unreadable.

use std::io::Read;
use std::path::{Component, Path, PathBuf};

use super::file_list::plain;
use super::path_from_git_bytes;
use crate::data::fs::work_tree::{WorkTree, WorkTreeEntry};

/// Why the commit is not known, for a message.
type Reason = &'static str;
type Result<T> = std::result::Result<T, Reason>;

/// Far above what `.git`, `HEAD` or the file of one ref needs.
const MAX_SMALL_BYTES: u64 = 8 << 10;
/// Hundreds of thousands of refs.
const MAX_PACKED_REFS_BYTES: u64 = 64 << 20;
/// As Git's own limit.
const MAX_SYMBOLIC_REFS: usize = 5;

const UNREADABLE: Reason = "a file of its Git directory can't be read";
const UNEXPECTED: Reason = "its Git directory has an unexpected layout";

/// The commit of the repository at `path` in the work tree `root`, which is
/// opened as `tree`. `git_dir` is the outer repository's own Git directory, in
/// a linked worktree the worktree's: Git puts `modules/` there. `digits` is the
/// length of an object ID of the outer repository.
pub(super) fn nested_head(
    root: &Path,
    tree: &WorkTree,
    git_dir: &Path,
    path: &Path,
    digits: usize,
) -> Result<String> {
    let dot_git = path.join(".git");
    match entry(tree, &dot_git)? {
        WorkTreeEntry::Directory { .. } => head(tree, &dot_git, digits),
        WorkTreeEntry::File { file, .. } => {
            let text = read(file, MAX_SMALL_BYTES)?;
            let target = text.strip_prefix(b"gitdir: ").ok_or(UNEXPECTED)?;
            let below = below_modules(&root.join(path), trim_end(target), git_dir)
                .ok_or("its Git directory is outside this repository's own")?;
            // The agent's text only selects names below a directory that is
            // opened from its known path.
            let trusted = WorkTree::open(git_dir).map_err(|_| UNREADABLE)?;
            head(&trusted, &below, digits)
        }
        WorkTreeEntry::Link(_) => Err(UNEXPECTED),
        WorkTreeEntry::Absent => Err("there is no Git repository"),
    }
}

/// Resolve `target` against the directory `from` without looking at any file,
/// and return it relative to `git_dir` if it is below `modules/` there.
fn below_modules(from: &Path, target: &[u8], git_dir: &Path) -> Option<PathBuf> {
    let mut resolved = plain(from);
    for part in path_from_git_bytes(target).components() {
        match part {
            Component::Prefix(_) | Component::RootDir | Component::Normal(_) => resolved.push(part),
            Component::CurDir => {}
            Component::ParentDir => {
                if !resolved.pop() {
                    return None;
                }
            }
        }
    }
    let below = resolved.strip_prefix(plain(git_dir)).ok()?;
    let name = below.strip_prefix("modules").ok()?;
    (!name.as_os_str().is_empty()).then(|| below.to_path_buf())
}

/// The commit of `HEAD` in the Git directory `dir` of `tree`.
fn head(tree: &WorkTree, dir: &Path, digits: usize) -> Result<String> {
    if !matches!(entry(tree, dir)?, WorkTreeEntry::Directory { .. }) {
        return Err(UNEXPECTED);
    }
    if !missing(tree, &dir.join("commondir"))? {
        return Err("it is a linked worktree of another repository");
    }
    if !missing(tree, &dir.join("reftable"))? {
        return Err("it keeps its refs in the reftable format");
    }
    // Without these, it is no repository for Git, either.
    for name in ["objects", "refs"] {
        if !matches!(
            entry(tree, &dir.join(name))?,
            WorkTreeEntry::Directory { .. }
        ) {
            return Err(UNEXPECTED);
        }
    }
    let mut name = "HEAD".to_owned();
    for _ in 0..=MAX_SYMBOLIC_REFS {
        let value = match loose(tree, &dir.join(&name))? {
            Some(value) => value,
            None if name == "HEAD" => return Err(UNEXPECTED),
            None => return packed(tree, dir, &name, digits),
        };
        let value = std::str::from_utf8(&value).map_err(|_| UNEXPECTED)?.trim();
        match value.strip_prefix("ref:") {
            Some(target) => name = ref_name(target.trim())?.to_owned(),
            None => return object_id(value, digits),
        }
    }
    Err("its HEAD goes through too many symbolic refs")
}

/// The content of a loose ref, or `None` if there is no such file.
fn loose(tree: &WorkTree, path: &Path) -> Result<Option<Vec<u8>>> {
    match entry(tree, path)? {
        WorkTreeEntry::File { file, .. } => read(file, MAX_SMALL_BYTES).map(Some),
        // Git leaves an empty directory where longer names were.
        WorkTreeEntry::Directory { .. } => Ok(None),
        WorkTreeEntry::Absent if missing(tree, path)? => Ok(None),
        _ => Err(UNEXPECTED),
    }
}

/// Find a ref in `packed-refs`: `<object> <name>` lines, a comment on top, and
/// `^<object>` lines about the tag above them.
fn packed(tree: &WorkTree, dir: &Path, name: &str, digits: usize) -> Result<String> {
    let path = dir.join("packed-refs");
    let file = match entry(tree, &path)? {
        WorkTreeEntry::File { file, .. } => file,
        WorkTreeEntry::Absent if missing(tree, &path)? => return Err(UNBORN),
        _ => return Err(UNEXPECTED),
    };
    for line in read(file, MAX_PACKED_REFS_BYTES)?.split(|byte| *byte == b'\n') {
        if line.is_empty() || matches!(line[0], b'#' | b'^') {
            continue;
        }
        let space = line.iter().position(|byte| *byte == b' ');
        let (object, found) = line.split_at(space.ok_or(UNEXPECTED)?);
        if &found[1..] == name.as_bytes() {
            let object = std::str::from_utf8(object).map_err(|_| UNEXPECTED)?;
            return object_id(object, digits);
        }
    }
    Err(UNBORN)
}

const UNBORN: Reason = "its branch has no commit";

/// Accept only what Git accepts as a ref's name, and what can be no path to
/// something else.
fn ref_name(name: &str) -> Result<&str> {
    let rest = name.strip_prefix("refs/").ok_or(UNEXPECTED)?;
    let valid = rest
        .split('/')
        .all(|part| !part.is_empty() && !part.starts_with('.') && !part.ends_with(".lock"));
    let forbidden = |c: char| c.is_control() || " ~^:?*[\\".contains(c);
    if !valid || name.contains("..") || name.contains(forbidden) {
        return Err(UNEXPECTED);
    }
    Ok(name)
}

fn object_id(text: &str, digits: usize) -> Result<String> {
    if !text.bytes().all(|byte| byte.is_ascii_hexdigit()) || text.bytes().all(|byte| byte == b'0') {
        return Err(UNEXPECTED);
    }
    if text.len() != digits {
        return Err("its object format differs from this repository's");
    }
    Ok(text.to_ascii_lowercase())
}

fn entry(tree: &WorkTree, path: &Path) -> Result<WorkTreeEntry> {
    tree.entry(path).map_err(|_| UNREADABLE)
}

fn missing(tree: &WorkTree, path: &Path) -> Result<bool> {
    tree.is_missing(path).map_err(|_| UNREADABLE)
}

fn read(file: std::fs::File, limit: u64) -> Result<Vec<u8>> {
    let mut bytes = Vec::new();
    file.take(limit + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| UNREADABLE)?;
    if bytes.len() as u64 > limit {
        return Err("a file of its Git directory is too large");
    }
    Ok(bytes)
}

fn trim_end(line: &[u8]) -> &[u8] {
    let end = line
        .iter()
        .rposition(|byte| !matches!(byte, b'\n' | b'\r'))
        .map_or(0, |at| at + 1);
    &line[..end]
}
