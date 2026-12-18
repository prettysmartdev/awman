//! The protected Git view in the final mount union (WI 0148).
//!
//! A plan's mounts overlap the workspace mount and one another by design.
//! This module converts a [`ProtectedGitMounts`] plan to overlays and checks
//! the complete union a backend is about to create: every plan mount present
//! exactly once and byte-equal, overlaps admitted only through the plan's own
//! exact chains, and no other mount (user `dir()`, CLI overlays, context,
//! output, settings, skills, prompt files, a second workspace) exposing
//! protected metadata under another name. See
//! `aspec/architecture/security.md`, "Worktree Git metadata protection".

use std::path::{Path, PathBuf};

use crate::data::git_layout::{GitMountKind, MountRef, ProtectedGitMounts};
use crate::engine::error::EngineError;

use super::OverlaySpec;

/// The overlays a plan contributes (parent first). The workspace mount is
/// not among them; the launch emits it as before.
pub fn plan_overlays(plan: &ProtectedGitMounts) -> Vec<OverlaySpec> {
    plan.mounts()
        .iter()
        .map(|m| OverlaySpec {
            host_path: m.host().to_path_buf(),
            container_path: m.guest().to_path_buf(),
            permission: m.permission(),
        })
        .collect()
}

fn mount_ref(o: &OverlaySpec) -> MountRef<'_> {
    MountRef {
        host: &o.host_path,
        guest: &o.container_path,
        permission: o.permission,
    }
}

fn canonical(path: &Path) -> PathBuf {
    std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

fn overlaps(a: &Path, b: &Path) -> bool {
    a.starts_with(b) || b.starts_with(a)
}

/// An omitted view must not become reachable through a second mount.
/// These roots are denials only and never authorize a bind source.
pub fn validate_unmounted_aliases(
    boundaries: &[(PathBuf, Vec<PathBuf>)],
    mounts: &[OverlaySpec],
) -> Result<(), EngineError> {
    for (checkout, roots) in boundaries {
        for mount in mounts {
            let host = canonical(&mount.host_path);
            if roots
                .iter()
                .any(|root| crate::data::git_layout::host_paths_overlap(&host, root))
            {
                return Err(EngineError::Config(format!(
                    "overlay {} exposes protected Git metadata of {}",
                    mount.host_path.display(),
                    checkout.display()
                )));
            }
        }
    }
    Ok(())
}

/// Whether `o` is a plan mount or the owning workspace mount of any plan.
fn is_member(plans: &[&ProtectedGitMounts], o: &OverlaySpec) -> bool {
    plans
        .iter()
        .any(|p| p.is_plan_mount(mount_ref(o)) || p.is_workspace_mount(mount_ref(o)))
}

/// Whether the pair `(a, b)` is admitted by one plan's exact nesting.
pub fn admitted_pair(plans: &[&ProtectedGitMounts], a: &OverlaySpec, b: &OverlaySpec) -> bool {
    plans
        .iter()
        .any(|p| p.allows_nested(mount_ref(a), mount_ref(b)))
}

/// Check the final union `mounts` (with guest-only `tmpfs`) against
/// `plans`:
///
/// - each plan's workspace mount is present exactly once, and each plan
///   mount exactly once and byte-equal; plan sources exist with the planned
///   kind and are not symlinks;
/// - no other mount's canonical host source equals, contains or lies inside
///   a protected root of any plan (the alias rule);
/// - no other mount and no tmpfs targets, sits inside or (for mounts)
///   contains a plan destination, except a plan's own workspace mount.
pub fn validate_union(
    plans: &[&ProtectedGitMounts],
    mounts: &[OverlaySpec],
    tmpfs: &[PathBuf],
) -> Result<(), EngineError> {
    let bad = |s: String| EngineError::Config(s);
    for plan in plans {
        plan.verify_reuse()?;
        let workspaces = mounts
            .iter()
            .filter(|o| plan.is_workspace_mount(mount_ref(o)))
            .count();
        let at_workspace = mounts
            .iter()
            .filter(|o| o.container_path == plan.workspace_guest())
            .count();
        if workspaces != 1 || at_workspace != 1 {
            return Err(bad(format!(
                "the protected Git view of {} requires exactly one workspace mount of that checkout at {} with its planned access",
                plan.layout().checkout_root().display(),
                plan.workspace_guest().display()
            )));
        }
        for m in plan.mounts() {
            let at: Vec<_> = mounts
                .iter()
                .filter(|o| o.container_path == m.guest())
                .collect();
            if at.len() != 1 || !plan.is_plan_mount(mount_ref(at[0])) {
                return Err(bad(format!(
                    "protected Git mount {} differs from the plan for {}",
                    m.guest().display(),
                    plan.layout().checkout_root().display()
                )));
            }
            let kind_ok = std::fs::symlink_metadata(m.host()).is_ok_and(|meta| {
                !meta.file_type().is_symlink()
                    && match m.kind() {
                        GitMountKind::Directory => meta.is_dir(),
                        GitMountKind::File => meta.is_file(),
                    }
            });
            if !kind_ok {
                return Err(EngineError::UnsupportedGitLayout {
                    path: m.host().to_path_buf(),
                    reason: "a protected Git mount source changed or disappeared before launch"
                        .into(),
                });
            }
        }
    }
    for (i, a) in plans.iter().enumerate() {
        for b in plans.iter().skip(i + 1) {
            let a_roots = a.layout().protected_roots();
            if a_roots.iter().any(|r| b.aliases_protected(r))
                || overlaps(a.layout().checkout_root(), b.layout().checkout_root())
            {
                return Err(bad(format!(
                    "repositories {} and {} share protected Git metadata",
                    a.layout().checkout_root().display(),
                    b.layout().checkout_root().display()
                )));
            }
        }
    }
    for o in mounts {
        if is_member(plans, o) {
            continue;
        }
        let host = canonical(&o.host_path);
        for plan in plans {
            if plan.aliases_protected(&host) || plan.aliases_protected(&o.host_path) {
                return Err(bad(format!(
                    "overlay {} exposes protected Git metadata of {}",
                    o.host_path.display(),
                    plan.layout().checkout_root().display()
                )));
            }
            let workspace_guest = plan.workspace_guest();
            for m in plan.mounts() {
                if overlaps(&o.container_path, m.guest()) && o.container_path != workspace_guest {
                    return Err(bad(format!(
                        "overlay {} would hide or replace protected Git mount {}",
                        o.container_path.display(),
                        m.guest().display()
                    )));
                }
            }
        }
    }
    for path in tmpfs {
        for plan in plans {
            for m in plan.mounts() {
                if path.starts_with(m.guest()) {
                    return Err(bad(format!(
                        "tmpfs {} would hide protected Git mount {}",
                        path.display(),
                        m.guest().display()
                    )));
                }
            }
        }
    }
    Ok(())
}

/// Refuse plans that need nested protection on a runtime that cannot
/// enforce it. Read-only plans need none.
pub fn require_view_support(
    plans: &[&ProtectedGitMounts],
    supported: bool,
    runtime: &str,
) -> Result<(), EngineError> {
    if supported {
        return Ok(());
    }
    if let Some(plan) = plans.iter().find(|p| p.needs_nested_protection()) {
        return Err(EngineError::ProtectedGitViewUnsupported {
            runtime: runtime.to_string(),
            path: plan.layout().checkout_root().to_path_buf(),
        });
    }
    Ok(())
}

#[cfg(test)]
#[path = "protected_git_tests.rs"]
mod tests;
