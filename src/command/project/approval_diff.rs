//! Approval review: the binding diff between the private approved baseline
//! and a freshly verified current record (WI 0118, F11).
//!
//! Read model types are in `data::project::binding_diff`; the baseline comes
//! from `ProjectApprovalStore::approved_baseline`. A legacy digest-only
//! approval yields `BindingDiffBaseline::LegacyUnavailable` with every
//! current binding and no invented changes. The frame protocol
//! (`ProjectRequest::ApprovalReview`) and `GET /v1/projects/{id}/approval`
//! are already registered and call [`ApprovalReview`].
use super::ops::{not_local_owner, ProjectOpError, ProjectOperations};
use super::session::{is_protected, overlap_problems, RootCheck};
use crate::data::project::ProjectErrorCode;
use crate::data::project::{
    approval::{ApprovedBaseline, ProjectApprovalStore},
    BindingChange, BindingDiffBaseline, BindingDiffEntry, BindingDiffIssue, BindingMountScope,
    BindingSource, ProjectBindingDiff, ProjectId, ProjectMetadata, ProjectRecord, RepoBinding,
};
use crate::data::session::GitRootResolver;
use std::path::{Path, PathBuf};

pub struct ApprovalReview<'a, 'o> {
    ops: &'o ProjectOperations<'a>,
}

impl<'a, 'o> ApprovalReview<'a, 'o> {
    pub fn new(ops: &'o ProjectOperations<'a>) -> Self {
        Self { ops }
    }

    /// The review a local owner reads before approving. Owner-only, like
    /// approval itself.
    pub fn review(&self, id: ProjectId) -> Result<ProjectBindingDiff, ProjectOpError> {
        if !self.ops.authorizer().is_local_owner() {
            return Err(not_local_owner("review the approval of"));
        }
        let record = self.ops.store().find(id)?;
        self.review_record(&record)
    }

    /// The review of an already loaded record (re-read by the caller just
    /// before this call). Owner-only.
    pub fn review_record(
        &self,
        record: &ProjectRecord,
    ) -> Result<ProjectBindingDiff, ProjectOpError> {
        if !self.ops.authorizer().is_local_owner() {
            return Err(not_local_owner("review the approval of"));
        }
        let approvals = ProjectApprovalStore::from_env(self.ops.env()).map_err(|e| {
            ProjectOpError::new(ProjectErrorCode::ProjectUnavailable, e.to_string())
        })?;
        let baseline = approvals
            .approved_baseline(record.metadata.id)
            .map_err(|e| ProjectOpError::new(ProjectErrorCode::ProjectApprovalBaselineInvalid, format!("{e}; check access to awman's private approval storage and repair or restore the reported file from a valid backup, then run `awman project approve {}` again", super::actions::shell_quote(record.metadata.name.as_str()))))?;
        let mut diff = binding_diff(
            baseline.as_ref(),
            &record.metadata,
            record.revision.as_str(),
            &canonical_of,
        );
        diff.issues = self.current_issues(&record.metadata);
        Ok(diff)
    }

    /// Problems with the *current* bindings a reviewer must see: an
    /// unresolvable or moved path, a symlink, a protected location, a Git
    /// root that is gone, a shared Git common directory, nested roots and
    /// submodule checkouts.
    fn current_issues(&self, metadata: &ProjectMetadata) -> Vec<BindingDiffIssue> {
        let mut issues = vec![];
        let mut checks: Vec<(usize, PathBuf)> = vec![];
        for (i, repo) in metadata.repos.iter().enumerate() {
            let BindingSource::Local { root } = &repo.source else {
                issues.push(issue(
                    repo,
                    ProjectErrorCode::ProjectBindingUnavailable,
                    "remote bindings need clone provisioning on this daemon, which is not available; clone the repository locally and have the owner replace this binding with the local checkout before approving".into(),
                ));
                continue;
            };
            let canonical = match root.canonicalize() {
                Ok(c) if c.is_dir() => c,
                Ok(c) => {
                    issues.push(issue(
                        repo,
                        ProjectErrorCode::ProjectBindingUnavailable,
                        format!("{} is not a directory; restore the checkout directory or correct this binding in the project's config.json, then review approval again", c.display()),
                    ));
                    continue;
                }
                Err(e) => {
                    issues.push(issue(
                        repo,
                        ProjectErrorCode::ProjectBindingUnavailable,
                        format!("cannot open {}: {e}; restore access to the checkout or correct this binding in the project's config.json, then review approval again", root.display()),
                    ));
                    continue;
                }
            };
            if &canonical != root {
                issues.push(issue(
                    repo,
                    ProjectErrorCode::ProjectBindingSymlink,
                    format!(
                        "{} now resolves to {} (a symbolic link or reparse point changed); restore the original directory or have the owner update the binding to the intended real directory before reviewing approval again",
                        root.display(),
                        canonical.display()
                    ),
                ));
            }
            if is_protected(&canonical, self.ops.store(), Some(self.ops.env())) {
                issues.push(issue(
                    repo,
                    ProjectErrorCode::ProjectBindingUnauthorized,
                    format!(
                        "{} is a protected awman or credential location; have the owner replace this binding with a repository or working directory outside these protected locations before approving",
                        canonical.display()
                    ),
                ));
            }
            if repo.mount_scope == BindingMountScope::GitRoot {
                let git_root = GitRootResolver::resolve(self.ops.git(), &canonical)
                    .ok()
                    .and_then(|r| r.canonicalize().ok());
                if git_root.as_deref() != Some(canonical.as_path()) {
                    issues.push(issue(
                        repo,
                        ProjectErrorCode::ProjectBindingNotGitRoot,
                        format!("{} is not a Git root; restore the checkout's Git metadata or have the owner correct the binding path and mount scope before approving", canonical.display()),
                    ));
                }
            }
            checks.push((i, canonical));
        }
        let roots: Vec<RootCheck<'_>> = checks
            .iter()
            .map(|(i, root)| RootCheck {
                slug: metadata.repos[*i].slug.as_str(),
                root,
            })
            .collect();
        for (j, code, message) in overlap_problems(&roots) {
            issues.push(BindingDiffIssue {
                binding: Some(metadata.repos[checks[j].0].id),
                code,
                message,
            });
        }
        issues
    }
}

fn issue(repo: &RepoBinding, code: ProjectErrorCode, message: String) -> BindingDiffIssue {
    BindingDiffIssue {
        binding: Some(repo.id),
        code,
        message,
    }
}

/// The canonical root a stored local root resolves to now, when it differs.
fn canonical_of(root: &Path) -> Option<PathBuf> {
    root.canonicalize().ok().filter(|c| c != root)
}

fn source_of(repo: &RepoBinding) -> String {
    match &repo.source {
        BindingSource::Local { root } => root.display().to_string(),
        BindingSource::Remote { repo_url, branch } => match branch {
            Some(branch) => format!("{repo_url}#{branch}"),
            None => repo_url.clone(),
        },
    }
}

fn entry(
    repo: &RepoBinding,
    primary: crate::data::project::RepoBindingId,
    canonical: &dyn Fn(&Path) -> Option<PathBuf>,
) -> BindingDiffEntry {
    BindingDiffEntry {
        id: repo.id,
        slug: repo.slug.to_string(),
        source: source_of(repo),
        canonical_root: match &repo.source {
            BindingSource::Local { root } => canonical(root).map(|c| c.display().to_string()),
            BindingSource::Remote { .. } => None,
        },
        mount_scope: repo.mount_scope,
        is_primary: repo.id == primary,
    }
}

/// The pure binding diff. The "before" side is only ever `baseline`; the
/// project file is never its own history. `canonical` resolves a stored
/// root to its current canonical form (injected for tests).
pub fn binding_diff(
    baseline: Option<&ApprovedBaseline>,
    current: &ProjectMetadata,
    current_revision: &str,
    canonical: &dyn Fn(&Path) -> Option<PathBuf>,
) -> ProjectBindingDiff {
    let entries: Vec<BindingDiffEntry> = current
        .repos
        .iter()
        .map(|r| entry(r, current.primary_repo_id, canonical))
        .collect();
    let (kind, approved_digest, changes) = match baseline {
        None => (BindingDiffBaseline::NeverApproved, None, vec![]),
        Some(ApprovedBaseline::LegacyDigestOnly { digest }) => (
            BindingDiffBaseline::LegacyUnavailable,
            Some(digest.clone()),
            vec![],
        ),
        Some(ApprovedBaseline::Recorded { metadata, digest }) => (
            BindingDiffBaseline::Recorded,
            Some(digest.clone()),
            changes(metadata, current, canonical),
        ),
    };
    ProjectBindingDiff {
        baseline: kind,
        approved_digest,
        current_digest: current.digest(),
        current_revision: current_revision.to_string(),
        changes,
        current: entries,
        current_setup_source: current.setup_source,
        issues: vec![],
    }
}

fn changes(
    before: &ProjectMetadata,
    after: &ProjectMetadata,
    canonical: &dyn Fn(&Path) -> Option<PathBuf>,
) -> Vec<BindingChange> {
    let mut out = vec![];
    if before.name != after.name {
        out.push(BindingChange::Renamed {
            from: before.name.to_string(),
            to: after.name.to_string(),
        });
    }
    for old in &before.repos {
        match after.binding(old.id) {
            None => out.push(BindingChange::Removed {
                binding: entry(old, before.primary_repo_id, canonical),
            }),
            Some(new) => {
                if old.source != new.source {
                    out.push(BindingChange::Moved {
                        id: new.id,
                        slug: new.slug.to_string(),
                        from: source_of(old),
                        to: source_of(new),
                    });
                }
                if old.slug != new.slug {
                    out.push(BindingChange::SlugChanged {
                        id: new.id,
                        from: old.slug.to_string(),
                        to: new.slug.to_string(),
                    });
                }
                if old.mount_scope != new.mount_scope {
                    out.push(BindingChange::MountScopeChanged {
                        id: new.id,
                        slug: new.slug.to_string(),
                        from: old.mount_scope,
                        to: new.mount_scope,
                    });
                }
            }
        }
    }
    for new in &after.repos {
        if before.binding(new.id).is_none() {
            out.push(BindingChange::Added {
                binding: entry(new, after.primary_repo_id, canonical),
            });
        }
    }
    if before.primary_repo_id != after.primary_repo_id {
        out.push(BindingChange::PrimaryChanged {
            from: before.primary_repo_id,
            to: after.primary_repo_id,
        });
    }
    if before.setup_source != after.setup_source {
        out.push(BindingChange::SetupSourceChanged {
            from: before.setup_source,
            to: after.setup_source,
        });
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::data::project::{
        ProjectName, RepoBindingId, RepoSlug, SetupSource, PROJECT_SCHEMA_VERSION,
    };

    fn binding(slug: &str, root: &str) -> RepoBinding {
        RepoBinding {
            id: RepoBindingId::new(),
            slug: RepoSlug::parse(slug).unwrap(),
            source: BindingSource::Local { root: root.into() },
            mount_scope: BindingMountScope::GitRoot,
        }
    }

    fn metadata(repos: Vec<RepoBinding>) -> ProjectMetadata {
        ProjectMetadata {
            schema_version: PROJECT_SCHEMA_VERSION,
            id: ProjectId::new(),
            name: ProjectName::parse("Shop").unwrap(),
            primary_repo_id: repos[0].id,
            repos,
            setup_source: SetupSource::PrimaryRepo,
        }
    }

    fn none(_: &Path) -> Option<PathBuf> {
        None
    }

    #[test]
    fn a_recorded_baseline_reports_every_kind_of_binding_change() {
        let app = binding("app", "/work/app");
        let lib = binding("lib", "/work/lib");
        let before = metadata(vec![app.clone(), lib.clone()]);
        let mut after = before.clone();
        after.name = ProjectName::parse("Store").unwrap();
        after.repos[0].source = BindingSource::Local {
            root: "/elsewhere/app".into(),
        };
        after.repos[0].mount_scope = BindingMountScope::Directory;
        after.repos.remove(1);
        let api = binding("api", "/work/api");
        after.repos.push(api.clone());
        after.primary_repo_id = api.id;
        after.setup_source = SetupSource::Project;
        let baseline = ApprovedBaseline::Recorded {
            digest: before.digest(),
            metadata: Box::new(before.clone()),
        };
        let diff = binding_diff(Some(&baseline), &after, "rev", &none);
        assert_eq!(diff.baseline, BindingDiffBaseline::Recorded);
        assert_eq!(
            diff.approved_digest.as_deref(),
            Some(before.digest().as_str())
        );
        assert_eq!(diff.current.len(), 2);
        let kinds: Vec<_> = diff
            .changes
            .iter()
            .map(|c| {
                serde_json::to_value(c).unwrap()["change"]
                    .as_str()
                    .unwrap()
                    .to_string()
            })
            .collect();
        assert_eq!(
            kinds,
            [
                "renamed",
                "moved",
                "mount_scope_changed",
                "removed",
                "added",
                "primary_changed",
                "setup_source_changed"
            ]
        );
    }

    #[test]
    fn a_legacy_baseline_shows_every_current_binding_and_invents_no_changes() {
        let current = metadata(vec![
            binding("app", "/work/app"),
            binding("lib", "/work/lib"),
        ]);
        let legacy = ApprovedBaseline::LegacyDigestOnly {
            digest: "00".into(),
        };
        let diff = binding_diff(Some(&legacy), &current, "rev", &none);
        assert!(diff.previous_unavailable());
        assert!(diff.changes.is_empty());
        assert_eq!(diff.current.len(), 2);
        assert!(diff.current[0].is_primary);
        let never = binding_diff(None, &current, "rev", &none);
        assert_eq!(never.baseline, BindingDiffBaseline::NeverApproved);
        assert!(never.approved_digest.is_none());
    }

    #[test]
    fn an_unchanged_project_has_an_empty_recorded_diff_and_symlinks_show_their_target() {
        let current = metadata(vec![binding("app", "/work/app")]);
        let baseline = ApprovedBaseline::Recorded {
            digest: current.digest(),
            metadata: Box::new(current.clone()),
        };
        let link = |_: &Path| Some(PathBuf::from("/real/app"));
        let diff = binding_diff(Some(&baseline), &current, "rev", &link);
        assert!(diff.changes.is_empty());
        assert_eq!(diff.current[0].canonical_root.as_deref(), Some("/real/app"));
    }
}
