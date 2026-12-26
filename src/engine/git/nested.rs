//! Submodules and other Git repositories inside a work tree.
//!
//! awman does not start Git inside them: such a child reads the nested
//! repository's own configuration, which can name programs. `status` and
//! worktree `diff` therefore run with [`IGNORE_NESTED_EDITS`], and callers that
//! decide something on a clean tree name what was not checked.

use std::path::{Path, PathBuf};

use super::session_worktree::{failed, observe};
use super::{path_from_git_bytes, GitEngine};
use crate::data::fs::work_tree::{WorkTree, WorkTreeEntry};
use crate::data::message::{MessageLevel, UserMessage, UserMessageSink};
use crate::engine::error::EngineError;

/// For `status`, `diff` and `diff-files`: a submodule at another commit is
/// reported, uncommitted edits inside it are not. Unlike a `-c` setting, the
/// option also overrides `submodule.<name>.ignore`.
pub(super) const IGNORE_NESTED_EDITS: &str = "--ignore-submodules=dirty";

/// How many repositories a report names one by one.
const NAMED_LIMIT: usize = 10;

/// The checked-out submodules and other repositories inside a work tree.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct NestedRepositories {
    root: PathBuf,
    paths: Vec<String>,
}

impl NestedRepositories {
    pub fn is_empty(&self) -> bool {
        self.paths.is_empty()
    }

    /// `/`-separated paths relative to the work tree, fit for display.
    pub fn paths(&self) -> &[String] {
        &self.paths
    }

    /// One sentence for each repository that awman did not look inside.
    pub fn notices(&self) -> Vec<String> {
        let root = self.root.display();
        let mut notices: Vec<_> = self
            .paths
            .iter()
            .take(NAMED_LIMIT)
            .map(|path| {
                format!(
                    "{path}: awman did not check inside this submodule/nested repository (in {root})"
                )
            })
            .collect();
        if let Some(more) = self.paths.len().checked_sub(NAMED_LIMIT + 1) {
            notices.push(format!(
                "{} more submodules/nested repositories in {root} were not checked",
                more + 1
            ));
        }
        notices
    }

    /// The paths in one line, shortened like [`Self::notices`].
    pub fn summary(&self) -> String {
        summary(&self.paths)
    }

    /// Write [`Self::notices`] to `sink` as warnings.
    pub fn report<S: UserMessageSink + ?Sized>(&self, sink: &mut S) {
        for text in self.notices() {
            sink.write_message(UserMessage {
                level: MessageLevel::Warning,
                text,
            });
        }
    }
}

impl GitEngine {
    /// Find the repositories inside the work tree at `root`, the top level of
    /// a checkout: submodules with files on disk, and untracked repositories
    /// that no ignore rule covers.
    ///
    /// `ls-files` starts no other program, and a submodule's directory is
    /// opened without following links. One that cannot be read is listed.
    pub fn nested_repositories(&self, root: &Path) -> Result<NestedRepositories, EngineError> {
        let list = |args: &[&str]| -> Result<Vec<u8>, EngineError> {
            let output = observe(self.env(), root, args)?;
            match output.status.success() {
                true => Ok(output.stdout),
                false => Err(failed(args, &output)),
            }
        };
        let tracked = list(&["ls-files", "--stage", "-z"])?;
        let untracked = list(&["ls-files", "-z", "--others", "--exclude-standard"])?;

        // Git names a repository as one directory, and nothing else so.
        let mut paths: Vec<String> = records(&untracked)
            .filter_map(|path| path.strip_suffix(b"/").map(display))
            .collect();
        let mut submodules = records(&tracked)
            .filter(|record| record.starts_with(b"160000 "))
            // `<mode> <object> <stage>\t<path>`
            .filter_map(|record| record.splitn(2, |b| *b == b'\t').nth(1))
            .peekable();
        if submodules.peek().is_some() {
            // Only below the root are links the work tree's own.
            let tree = root
                .canonicalize()
                .and_then(|root| WorkTree::open(&root))
                .map_err(|e| EngineError::io(root, e))?;
            let unpopulated = |path: &[u8]| {
                matches!(
                    tree.entry(&path_from_git_bytes(path)),
                    Ok(WorkTreeEntry::Directory { empty: true }
                        | WorkTreeEntry::File { .. }
                        | WorkTreeEntry::Link(_)
                        | WorkTreeEntry::Absent)
                )
            };
            paths.extend(submodules.filter(|path| !unpopulated(path)).map(display));
        }
        // An unmerged submodule has one record per stage.
        paths.sort();
        paths.dedup();
        Ok(NestedRepositories {
            root: root.to_path_buf(),
            paths,
        })
    }
}

fn records(output: &[u8]) -> impl Iterator<Item = &[u8]> {
    output.split(|b| *b == 0).filter(|r| !r.is_empty())
}

/// These paths in one line, and only a number for those after the first ten.
pub(super) fn summary(paths: &[String]) -> String {
    let mut text = paths[..paths.len().min(NAMED_LIMIT)].join(", ");
    if paths.len() > NAMED_LIMIT {
        text.push_str(&format!(" and {} more", paths.len() - NAMED_LIMIT));
    }
    text
}

/// A path for a message: control characters are escaped.
pub(super) fn display(path: &[u8]) -> String {
    let mut text = String::new();
    for c in String::from_utf8_lossy(path).chars() {
        match c.is_control() {
            true => text.extend(c.escape_default()),
            false => text.push(c),
        }
    }
    text
}
