//! Publishing an interrupted run's history after the profile moved on.
//!
//! While a run waits for its command secrets, other commands may publish
//! newer generations. Its history then joins the newest generation instead of
//! replacing it: what only the run changed is taken from the run, everything
//! else stays as the newest generation has it.

use super::{list_files, ExportedSnapshot, ProfileStateSpec};
use crate::data::fs::path_guard::TrustedBase;
use crate::data::fs::private_files::create_private_dir;
use crate::engine::auth::redaction::RedactionSet;
use crate::engine::error::EngineError;
use std::collections::BTreeSet;
use std::io::Read;
use std::path::Path;

impl ProfileStateSpec {
    /// Export `run` through `redaction`, and merge it into `current` by file.
    /// `hooks` are the run's qualified aw hooks; the sessions that aw's rules
    /// refuse are named in the result.
    /// `base` is the generation that the run started from. A file that both
    /// sides changed stays as `current` has it; the caller checks that the
    /// conversation itself is in the result.
    pub fn export_merged(
        &self,
        run: &Path,
        staging: &Path,
        redaction: &RedactionSet,
        hooks: &std::collections::BTreeMap<String, String>,
        base: &TrustedBase,
        current: &TrustedBase,
    ) -> Result<ExportedSnapshot, EngineError> {
        let exported = self.export_qualified(run, staging, Some(redaction), hooks)?;
        let tree = staging.join("tree");
        let mut paths = BTreeSet::new();
        for root in [tree.as_path(), &**current] {
            let mut files = Vec::new();
            list_files(root, root, &mut files)?;
            paths.extend(files.into_iter().map(|(path, _)| path));
        }
        for path in paths {
            let (theirs, ours) = (current.join(&path), tree.join(&path));
            if same(&theirs, &base.join(&path))? {
                continue; // Only the run can have changed it.
            }
            remove(&ours)?;
            if theirs.symlink_metadata().is_ok() {
                if let Some(parent) = ours.parent() {
                    create_private_dir(parent)?;
                }
                std::fs::copy(&theirs, &ours).map_err(|e| EngineError::io(&ours, e))?;
            }
        }
        Ok(ExportedSnapshot {
            history_unavailable: exported.history_unavailable,
            refused: exported.refused,
            ..self.snapshot(&tree, staging)?
        })
    }
}

fn remove(path: &Path) -> Result<(), EngineError> {
    match std::fs::remove_file(path) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(EngineError::io(path, e)),
        _ => Ok(()),
    }
}

/// Whether both files are absent, or hold the same bytes.
fn same(a: &Path, b: &Path) -> Result<bool, EngineError> {
    let open = |path: &Path| match std::fs::File::open(path) {
        Ok(file) => Ok(Some(file)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(EngineError::io(path, e)),
    };
    let (a_file, b_file) = match (open(a)?, open(b)?) {
        (Some(a), Some(b)) => (a, b),
        (None, None) => return Ok(true),
        _ => return Ok(false),
    };
    let size = |path: &Path, file: &std::fs::File| {
        file.metadata()
            .map(|meta| meta.len())
            .map_err(|e| EngineError::io(path, e))
    };
    if size(a, &a_file)? != size(b, &b_file)? {
        return Ok(false);
    }
    let bytes = |file| std::io::BufReader::new(file).bytes();
    for (left, right) in bytes(a_file).zip(bytes(b_file)) {
        let left = left.map_err(|e| EngineError::io(a, e))?;
        if left != right.map_err(|e| EngineError::io(b, e))? {
            return Ok(false);
        }
    }
    Ok(true)
}
