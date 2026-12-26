//! Read-only evidence that deleting a directory loses no Git work.
//!
//! Nothing here contacts a remote: "published" means reachable from a
//! remote-tracking ref of a remote the repository still has. An unanswered
//! question is an error or a stated reason, never "nothing to lose".

use std::path::{Path, PathBuf};
use std::process::Output;

use super::file_list::{nul_separated, split_entry};
use super::nested::{display, IGNORE_NESTED_EDITS};
use super::session_worktree::{failed, git_observe_content_ok, git_observe_ok, observe};
use super::{host_command, path_from_git_bytes, GitEngine};
use crate::engine::error::EngineError;

impl GitEngine {
    /// The commit `refs/heads/<branch>` points at, or `None` without one.
    pub fn branch_tip(&self, repo: &Path, branch: &str) -> Result<Option<String>, EngineError> {
        let reference = format!("refs/heads/{branch}");
        git_observe_ok(self.env(), repo, &["check-ref-format", &reference])?;
        let args = ["rev-parse", "--verify", "--quiet", &reference];
        let output = observe(self.env(), repo, &args)?;
        match output.status.code() {
            Some(0) => Ok(Some(
                String::from_utf8_lossy(&output.stdout).trim().to_owned(),
            )),
            Some(1) => Ok(None),
            _ => Err(failed(&args, &output)),
        }
    }

    /// A remote-tracking ref of a configured remote that contains `commit`.
    pub fn publishing_ref(&self, repo: &Path, commit: &str) -> Result<Option<String>, EngineError> {
        let remotes = self.remote_names(repo)?;
        let contains = format!("--contains={commit}");
        let refs = git_observe_ok(
            self.env(),
            repo,
            &[
                "for-each-ref",
                contains.as_str(),
                "--format=%(refname)",
                "refs/remotes",
            ],
        )?;
        Ok(refs
            .lines()
            .find(|name| {
                remotes
                    .iter()
                    .any(|remote| name.starts_with(&format!("refs/remotes/{remote}/")))
            })
            .map(str::to_string))
    }

    /// Why the files in `dir`, a directory Git does not register, are not
    /// all contained in `commit`. Missing files can be uncommitted deletions.
    /// An ignore pattern alone cannot prove that a file is disposable.
    ///
    /// Git compares through a private index, so neither `repo` nor `dir` is
    /// changed.
    pub fn work_beyond_commit(
        &self,
        repo: &Path,
        commit: &str,
        dir: &Path,
    ) -> Result<Option<String>, EngineError> {
        let common = PathBuf::from(git_observe_ok(
            self.env(),
            repo,
            &["rev-parse", "--path-format=absolute", "--git-common-dir"],
        )?);
        let scratch = tempfile::tempdir()
            .map_err(|e| EngineError::Git(format!("create private Git index: {e}")))?;
        let index = scratch.path().join("index");
        let git = |args: &[&str]| -> Result<Output, EngineError> {
            host_command::bounded_output(
                host_command::observation_command(self.env(), repo)?
                    .args(["-c", "core.sparseCheckout=false"])
                    .arg("--git-dir")
                    .arg(&common)
                    .arg("--work-tree")
                    .arg(dir)
                    .args(args)
                    .env("GIT_INDEX_FILE", &index)
                    .current_dir(dir),
                crate::engine::cleanup::control::DEFAULT_PROBE_TIMEOUT,
                "checking orphan worktree",
            )
        };
        let ok = |args: &[&str]| -> Result<Vec<u8>, EngineError> {
            let output = git(args)?;
            match output.status.success() {
                true => Ok(output.stdout),
                false => Err(failed(args, &output)),
            }
        };

        ok(&["read-tree", commit])?;
        // A submodule's files are not part of the commit.
        let staged = ok(&["ls-files", "--stage", "-z"])?;
        for entry in nul_separated(&staged) {
            let (fields, path) = split_entry(entry)?;
            if fields.starts_with("160000 ") && !is_vacant(&dir.join(path_from_git_bytes(path))) {
                let path = display(path);
                return Ok(Some(format!("it holds files of the submodule {path}")));
            }
        }
        // Exits 1 when files differ or are missing, which is judged below.
        let refreshed = git(&["update-index", "-q", "--refresh"])?;
        if !matches!(refreshed.status.code(), Some(0 | 1)) {
            return Err(failed(&["update-index", "--refresh"], &refreshed));
        }
        let changed = ok(&["diff-files", IGNORE_NESTED_EDITS, "--name-only", "-z"])?;
        if let Some(path) = nul_separated(&changed).next().map(display) {
            return Ok(Some(format!("{path} has uncommitted changes")));
        }
        let untracked = ok(&["ls-files", "--others", "-z"])?;
        if let Some(path) = nul_separated(&untracked).next().map(display) {
            return Ok(Some(format!("{path} is untracked")));
        }
        Ok(None)
    }

    /// Why the repository checked out at `clone` holds work that exists
    /// nowhere else. `None`: it is clean and every commit is published.
    pub fn unpublished_work(&self, clone: &Path) -> Result<Option<String>, EngineError> {
        let status = git_observe_content_ok(
            self.env(),
            clone,
            &[
                "status",
                "--porcelain",
                "--untracked-files=normal",
                "--ignored",
                IGNORE_NESTED_EDITS,
            ],
        )?;
        if !status.is_empty() {
            return Ok(Some("it has uncommitted or untracked files".into()));
        }
        if let Some(notice) = self.nested_repositories(clone)?.notices().first() {
            return Ok(Some(notice.clone()));
        }
        let remotes = self.remote_names(clone)?;
        if remotes.is_empty() {
            return Ok(Some("it has no remote its commits could be on".into()));
        }
        if self.list_worktree_entries(clone)?.len() > 1 {
            return Ok(Some("other worktrees belong to it".into()));
        }
        if !git_observe_ok(
            self.env(),
            clone,
            &["for-each-ref", "--format=%(refname)", "refs/stash"],
        )?
        .is_empty()
        {
            return Ok(Some("it has stashed changes".into()));
        }
        let mut args = vec![
            "rev-list",
            "--max-count=1",
            "HEAD",
            "--branches",
            "--tags",
            "--not",
        ];
        let patterns: Vec<_> = remotes
            .iter()
            .map(|name| format!("--remotes={name}/*"))
            .collect();
        args.extend(patterns.iter().map(String::as_str));
        let unpublished = git_observe_ok(self.env(), clone, &args)?;
        Ok((!unpublished.is_empty()).then(|| "it has commits no remote has".into()))
    }
}

/// Whether nothing is at the path of a submodule but an empty directory, or a
/// file, which Git compares itself. What can't be read is not vacant.
fn is_vacant(path: &Path) -> bool {
    use std::io::ErrorKind::{NotADirectory, NotFound};
    match std::fs::read_dir(path) {
        Ok(mut entries) => entries.next().is_none(),
        Err(error) => matches!(error.kind(), NotFound | NotADirectory),
    }
}
