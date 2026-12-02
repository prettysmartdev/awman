//! Destination and source conflicts around project context mounts.
//!
//! Two rules. A generic (`dir()` or command-authored) overlay never takes its
//! source from the project context stores: `context(project)` is the only
//! grant, and it names exactly the pinned project's directory. In a named
//! project, every context directory keeps its own mount at its own
//! destination, and no other mount may hide it or reach it with a different
//! permission.

use std::path::{Path, PathBuf};

use crate::data::fs::context_dirs::ContextDirResolver;
use crate::data::fs::overlay_paths::OverlayPathResolver;
use crate::data::project::paths::{PROJECT_CONTEXT_GUEST_PATH, SECONDARY_REPO_CONTEXT_GUEST_ROOT};
use crate::data::session::Session;
use crate::engine::container::options::OverlaySpec;
use crate::engine::error::EngineError;

/// `<context home>/project`, the parent of every project's context directory.
pub(super) struct ProjectContextHome(PathBuf);

impl ProjectContextHome {
    pub(super) fn resolve(session: &Session) -> Result<Self, EngineError> {
        let resolver = ContextDirResolver::from_env(session.env()).map_err(EngineError::Data)?;
        Ok(Self(OverlayPathResolver::canonicalize_lossy(
            &resolver.awman_home().join("context").join("project"),
        )))
    }

    /// Refuse `source` (already canonical) when it lies in the project context
    /// stores or contains them, whether or not any exist yet.
    pub(super) fn refuse_source(&self, source: &Path) -> Result<(), EngineError> {
        if source.starts_with(&self.0) || self.0.starts_with(source) {
            return Err(EngineError::Config(
                "a directory overlay cannot mount project context directories; use \
                 context(project) in a session of that project"
                    .into(),
            ));
        }
        Ok(())
    }
}

/// Add a named project's context mounts to its other overlays.
///
/// A general mount may alias a repository context store only inside a store
/// this launch already mounts through `context(repo)`. Any other source in or
/// above `repo_context_root` would reach a store the step does not mount (an
/// omitted repository's knowledge) or bypass the typed context permission.
pub(super) fn combine(
    others: Vec<OverlaySpec>,
    contexts: Vec<OverlaySpec>,
    repo_context_root: &Path,
) -> Result<Vec<OverlaySpec>, EngineError> {
    let repo_root = OverlayPathResolver::canonicalize_lossy(repo_context_root);
    let typed: Vec<PathBuf> = contexts
        .iter()
        .map(|c| OverlayPathResolver::canonicalize_lossy(&c.host_path))
        .filter(|source| source.starts_with(&repo_root))
        .collect();
    for other in &others {
        let guest = guest_path(&other.container_path);
        if [
            PROJECT_CONTEXT_GUEST_PATH,
            SECONDARY_REPO_CONTEXT_GUEST_ROOT,
        ]
        .iter()
        .any(|reserved| overlaps(&guest, Path::new(reserved)))
        {
            return Err(EngineError::Config(format!(
                "overlay destination '{}' overlaps a project context mount",
                other.container_path.display()
            )));
        }
    }
    let general = others.len();
    let mut out = others;
    for context in contexts {
        let guest = guest_path(&context.container_path);
        let source = OverlayPathResolver::canonicalize_lossy(&context.host_path);
        let mut duplicate = false;
        for mounted in &out {
            let mounted_guest = guest_path(&mounted.container_path);
            let mounted_source = OverlayPathResolver::canonicalize_lossy(&mounted.host_path);
            if mounted.permission != context.permission && overlaps(&source, &mounted_source) {
                return Err(EngineError::Config(format!(
                    "'{}' and '{}' mount the same files with different permissions",
                    mounted.container_path.display(),
                    context.container_path.display()
                )));
            }
            if mounted_guest == guest {
                if mounted_source != source || mounted.permission != context.permission {
                    return Err(EngineError::Config(format!(
                        "two mounts target the context destination '{}'",
                        context.container_path.display()
                    )));
                }
                duplicate = true;
            }
        }
        if !duplicate {
            out.push(context);
        }
    }
    for other in &out[..general] {
        let lexical = OverlayPathResolver::normalize_lexically(&other.host_path);
        for source in [
            OverlayPathResolver::canonicalize_lossy(&other.host_path),
            lexical,
        ] {
            if overlaps(&source, &repo_root) && !typed.iter().any(|t| source.starts_with(t)) {
                return Err(EngineError::Config(format!(
                    "overlay '{}' reaches repository context that this launch does not mount; \
                     use context(repo)",
                    other.container_path.display()
                )));
            }
        }
    }
    Ok(out)
}

/// A guest destination as the runtime will read it.
fn guest_path(path: &Path) -> PathBuf {
    OverlayPathResolver::normalize_lexically(path)
}

fn overlaps(a: &Path, b: &Path) -> bool {
    a.starts_with(b) || b.starts_with(a)
}
