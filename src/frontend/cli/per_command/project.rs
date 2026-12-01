//! CLI rendering of `project create|list|show|edit|approve|delete` results
//! (WI 0118).
//!
//! Presentation only: every value comes from the Layer 2 outcome.
use crate::command::project::management::{ProjectManageOutcome, ProjectManageView};
use crate::data::frontend_protocol::ProjectViewWire;
use crate::data::instance_snapshot::ProjectEntryStatus;
use crate::data::project::{
    BindingChange, BindingDiffBaseline, BindingMountScope, ProjectBindingDiff,
    ProjectEditorPreview, LEGACY_BASELINE_NOTICE,
};
use std::fmt::Write;

/// Text (or JSON with `--json`) for one management outcome.
pub(super) fn render_project_manage(outcome: &ProjectManageOutcome, json: bool) -> Option<String> {
    if json {
        return Some(outcome.result.to_string());
    }
    let Some(view) = &outcome.view else {
        return serde_json::to_string_pretty(&outcome.result).ok();
    };
    Some(render_view(view))
}

fn scope(s: BindingMountScope) -> &'static str {
    match s {
        BindingMountScope::GitRoot => "git root",
        BindingMountScope::Directory => "directory",
    }
}

fn status(s: &ProjectEntryStatus) -> String {
    match s {
        ProjectEntryStatus::Ready => "ready".into(),
        ProjectEntryStatus::NeedsApproval => {
            "needs approval (changed outside awman; run `awman project approve`)".into()
        }
        ProjectEntryStatus::Unavailable { message, .. } => format!("unavailable: {message}"),
    }
}

fn project_block(out: &mut String, p: &ProjectViewWire) {
    let _ = writeln!(out, "{}  ({})", p.name, p.id);
    let _ = writeln!(out, "  status:       {}", status(&p.status));
    let _ = writeln!(out, "  setup source: {}", p.setup_source.as_str());
    let _ = writeln!(out, "  folder:       {}", p.project_dir);
    let _ = writeln!(out, "  revision:     {}", p.revision);
    let _ = writeln!(out, "  repositories:");
    for r in &p.repos {
        let _ = writeln!(
            out,
            "    {}{}  {}  ({}, {})",
            r.slug,
            if r.is_primary { " [primary]" } else { "" },
            r.root_display,
            scope(r.mount_scope),
            r.guest_path
        );
    }
}

fn review_block(out: &mut String, review: &ProjectBindingDiff) {
    match review.baseline {
        BindingDiffBaseline::Recorded if review.changes.is_empty() => {
            let _ = writeln!(out, "Changes since approval: none");
        }
        BindingDiffBaseline::Recorded => {
            let _ = writeln!(out, "Changes since approval:");
            for change in &review.changes {
                let _ = writeln!(out, "  {}", change_line(change, review));
            }
        }
        BindingDiffBaseline::LegacyUnavailable => {
            let _ = writeln!(out, "Changes since approval: {LEGACY_BASELINE_NOTICE}");
        }
        BindingDiffBaseline::NeverApproved => {
            let _ = writeln!(out, "Changes since approval: never approved");
        }
    }
    let _ = writeln!(
        out,
        "Current repositories (setup source {}):",
        review.current_setup_source.as_str()
    );
    for b in &review.current {
        let _ = write!(
            out,
            "  {}{}  {}  ({})",
            b.slug,
            if b.is_primary { " [primary]" } else { "" },
            b.source,
            scope(b.mount_scope)
        );
        if let Some(canonical) = &b.canonical_root {
            let _ = write!(out, "  -> resolves to {canonical}");
        }
        let _ = writeln!(out);
    }
    if !review.issues.is_empty() {
        let _ = writeln!(out, "Problems:");
        for issue in &review.issues {
            let _ = writeln!(out, "  - {}", issue.message);
        }
    }
}

fn slug_of(review: &ProjectBindingDiff, id: crate::data::project::RepoBindingId) -> String {
    review
        .current
        .iter()
        .find(|b| b.id == id)
        .map(|b| b.slug.clone())
        .unwrap_or_else(|| id.to_string())
}

fn change_line(change: &BindingChange, review: &ProjectBindingDiff) -> String {
    match change {
        BindingChange::Added { binding } => {
            format!(
                "+ added {} ({}, {})",
                binding.slug,
                binding.source,
                scope(binding.mount_scope)
            )
        }
        BindingChange::Removed { binding } => {
            format!("- removed {} ({})", binding.slug, binding.source)
        }
        BindingChange::Moved { slug, from, to, .. } => format!("~ moved {slug}: {from} -> {to}"),
        BindingChange::SlugChanged { from, to, .. } => {
            format!("~ renamed repository {from} -> {to}")
        }
        BindingChange::MountScopeChanged { slug, from, to, .. } => {
            format!(
                "~ mount scope of {slug}: {} -> {}",
                scope(*from),
                scope(*to)
            )
        }
        BindingChange::PrimaryChanged { from, to } => format!(
            "~ primary: {} -> {}",
            slug_of(review, *from),
            slug_of(review, *to)
        ),
        BindingChange::SetupSourceChanged { from, to } => {
            format!("~ setup source: {} -> {}", from.as_str(), to.as_str())
        }
        BindingChange::Renamed { from, to } => format!("~ name: {from} -> {to}"),
    }
}

fn preview_block(out: &mut String, preview: &ProjectEditorPreview) {
    if preview.metadata_changes.is_empty() && preview.config_changes.is_empty() {
        let _ = writeln!(out, "No changes.");
    }
    for change in preview
        .metadata_changes
        .iter()
        .chain(&preview.config_changes)
    {
        let _ = writeln!(
            out,
            "  {}: {} -> {}",
            change.label,
            change.from.as_deref().unwrap_or("(none)"),
            change.to.as_deref().unwrap_or("(none)")
        );
    }
    if !preview.issues.is_empty() {
        let _ = writeln!(out, "Problems (nothing would be saved):");
        for issue in &preview.issues {
            let _ = writeln!(out, "  - {}", issue.message);
        }
    }
}

fn render_view(view: &ProjectManageView) -> String {
    let mut out = String::new();
    match view {
        ProjectManageView::List { projects } => {
            if projects.projects.is_empty() && projects.malformed.is_empty() {
                out.push_str(
                    "No projects. Create one with `awman project create NAME --repo PATH`.\n",
                );
            }
            for p in &projects.projects {
                let primary = p
                    .repos
                    .iter()
                    .find(|r| r.is_primary)
                    .map(|r| r.slug.as_str())
                    .unwrap_or("-");
                let _ = writeln!(
                    out,
                    "{}  {}  {} repo(s), primary {}  [{}]",
                    p.id,
                    p.name,
                    p.repos.len(),
                    primary,
                    status(&p.status)
                );
            }
            for m in &projects.malformed {
                let _ = writeln!(out, "unavailable  {}  {}", m.dir_name, m.message);
            }
        }
        ProjectManageView::Show {
            project, review, ..
        } => {
            project_block(&mut out, project);
            if let Some(review) = review {
                out.push('\n');
                review_block(&mut out, review);
            }
        }
        ProjectManageView::Created { project } => {
            out.push_str("Created project ");
            project_block(&mut out, project);
        }
        ProjectManageView::EditPreview { preview } => {
            out.push_str("Dry run; nothing was saved.\n");
            preview_block(&mut out, preview);
        }
        ProjectManageView::Edited { project, preview } => {
            preview_block(&mut out, preview);
            out.push_str("Saved project ");
            project_block(&mut out, project);
        }
        ProjectManageView::ApprovalReview { name, review } => {
            let _ = writeln!(out, "Review of project {name}");
            review_block(&mut out, review);
            let _ = writeln!(
                out,
                "\nNothing was approved. To approve exactly this revision run:\n  awman project approve {} --yes --revision {}",
                shell_word(name),
                review.current_revision
            );
        }
        ProjectManageView::Approved { project, review } => {
            review_block(&mut out, review);
            out.push_str("Approved project ");
            project_block(&mut out, project);
        }
        ProjectManageView::DeletePlan {
            name,
            project_dir,
            revision,
            repositories,
        } => {
            let _ = writeln!(
                out,
                "Deleting project {name} would remove its folder:\n  {project_dir}"
            );
            let _ = writeln!(out, "These repositories stay where they are, untouched:");
            for r in repositories {
                let _ = writeln!(out, "  {r}");
            }
            let _ = writeln!(
                out,
                "\nNothing was deleted. To delete it run:\n  awman project delete {} --yes --revision {revision}",
                shell_word(name)
            );
        }
        ProjectManageView::Deleted {
            name,
            project_dir,
            repositories,
        } => {
            let _ = writeln!(out, "Deleted project {name} ({project_dir}).");
            if !repositories.is_empty() {
                let _ = writeln!(out, "Its repositories were not touched:");
                for r in repositories {
                    let _ = writeln!(out, "  {r}");
                }
            }
        }
    }
    out.trim_end().to_string()
}

fn shell_word(name: &str) -> String {
    if !name.is_empty()
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
    {
        name.to_string()
    } else {
        format!("'{}'", name.replace('\'', "'\\''"))
    }
}
