//! Git settings that a host merge must not follow.

use std::path::Path;

use super::session_worktree::{failed, observe};
use super::GitEngine;
use crate::engine::error::EngineError;

/// `merge.autoStash` would stash first, and `stash` looks inside submodules.
/// The option also overrides `branch.<name>.mergeOptions`.
pub(super) const NO_AUTOSTASH: &str = "--no-autostash";

/// `branch.<name>.mergeOptions` could ask for a signed merge commit, which
/// starts the configured signing program. On the command line, this wins.
pub(super) const NO_GPG_SIGN: &str = "--no-gpg-sign";

impl GitEngine {
    /// Refuse a merge in `repo` when its Git configuration, in any scope, asks
    /// for signature checks: Git would run the configured signature program on
    /// the host. The check itself only reads settings.
    pub fn require_merge_without_signature_check(&self, repo: &Path) -> Result<(), EngineError> {
        let read = |args: &[&str]| -> Result<Option<String>, EngineError> {
            let output = observe(self.env(), repo, args)?;
            match output.status.code() {
                Some(0) => Ok(Some(
                    String::from_utf8_lossy(&output.stdout).trim().to_owned(),
                )),
                // Not set.
                Some(1) => Ok(None),
                _ => Err(failed(args, &output)),
            }
        };
        let refused = |setting: &str| {
            Err(EngineError::Git(format!(
                "nothing was merged in {}: the Git setting {setting} asks for a signature check, which makes Git run the configured signature program on this machine. Merge it yourself with `git merge`, or change the setting and retry",
                repo.display()
            )))
        };
        let verify = ["config", "--get", "--type=bool", "merge.verifySignatures"];
        if read(&verify)?.as_deref() == Some("true") {
            return refused("merge.verifySignatures");
        }
        // A detached HEAD has no per-branch options.
        let head = read(&["symbolic-ref", "--quiet", "HEAD"])?.unwrap_or_default();
        if let Some(branch) = head.strip_prefix("refs/heads/") {
            let key = format!("branch.{branch}.mergeOptions");
            let options = read(&["config", "--get", &key])?.unwrap_or_default();
            // Git accepts quotes and unambiguous abbreviations here.
            let options = options.replace(['"', '\'', '\\'], "");
            if options
                .split_whitespace()
                .any(|option| option.starts_with("--verify-s"))
            {
                return refused(&key);
            }
        }
        Ok(())
    }
}
