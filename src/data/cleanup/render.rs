//! The plan and its results as text. Every frontend prints these lines, so
//! no entry, reason, size or total is worded or computed twice.

use std::collections::BTreeSet;

use crate::data::cleanup::outcome::{CleanupItemResult, CleanupReport, CleanupState};
use crate::data::cleanup::plan::{ByteEstimate, ByteTotals, CleanupCategory, EstimateQuality};
use crate::data::host_settings_report::display_size;

/// Shown with the saved squad environment, before and after its removal.
pub const SQUAD_ENV_NOTE: &str = "a running squad keeps its environment in memory, but \
     a restart loses the stored copy";

/// One line of the result. A failed entry is an error for the user.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResultLine {
    pub failed: bool,
    pub text: String,
}

/// Names come from runtimes and repositories, so a control character in one
/// must not reach a terminal.
fn printable(text: &str) -> String {
    text.chars()
        .map(|c| if c.is_control() { '\u{fffd}' } else { c })
        .collect()
}

fn size(bytes: &ByteEstimate) -> String {
    match (bytes.reclaimable_bytes, bytes.logical_bytes) {
        (Some(b), _) if bytes.quality == EstimateQuality::Exact => display_size(b),
        (Some(b), _) => format!("about {}", display_size(b)),
        (None, Some(b)) => format!("{} logical, reclaimable unknown", display_size(b)),
        (None, None) => "size unknown".into(),
    }
}

/// Reclaimable and logical bytes apart, each saying what it leaves out.
fn totals(bytes: &ByteTotals) -> String {
    let mut text = match (bytes.reclaimable_bytes, bytes.unknown) {
        (0, unknown) if unknown > 0 => "reclaimable size unknown".to_string(),
        (b, unknown) => format!(
            "{}{} reclaimable",
            match (unknown > 0, bytes.estimated) {
                (true, _) => "at least ",
                (false, true) => "about ",
                (false, false) => "",
            },
            display_size(b)
        ),
    };
    if bytes.unknown > 0 && bytes.reclaimable_bytes > 0 {
        text.push_str(&format!(" ({} of unknown size)", bytes.unknown));
    }
    if bytes.logical_bytes > bytes.reclaimable_bytes {
        text.push_str(&format!(
            ", {} logical size",
            display_size(bytes.logical_bytes)
        ));
    }
    text
}

fn entry(item: &CleanupItemResult) -> String {
    let mut text = format!(
        "{} [{}] {}",
        printable(&item.label),
        printable(&item.store.describe()),
        size(&item.bytes)
    );
    if !item.reason.is_empty() && item.state != CleanupState::AlreadyAbsent {
        text.push_str(&format!(": {}", printable(&item.reason)));
    }
    text
}

impl CleanupReport {
    /// The entries in `state` under a heading, grouped by category.
    fn section(&self, heading: &str, state: CleanupState, lines: &mut Vec<String>) {
        let items: Vec<_> = self.items.iter().filter(|i| i.state == state).collect();
        if items.is_empty() {
            return;
        }
        lines.push(heading.to_string());
        let categories = CleanupCategory::ALL
            .into_iter()
            .chain([CleanupCategory::Unknown]);
        for category in categories {
            let items: Vec<_> = items.iter().filter(|i| i.category == category).collect();
            if items.is_empty() {
                continue;
            }
            lines.push(format!("  {} ({}):", category.label(), items.len()));
            for item in items {
                lines.push(format!("    - {}", entry(item)));
                if category == CleanupCategory::SquadEnvironment {
                    lines.push(format!("      Note: {SQUAD_ENV_NOTE}."));
                }
            }
        }
    }

    /// The whole plan: what would be removed, what is kept and why, what was
    /// skipped and why, and the deduplicated totals.
    pub fn render_plan(&self) -> String {
        let mut lines = Vec::new();
        self.section("To remove:", CleanupState::Eligible, &mut lines);
        self.section("Retained:", CleanupState::Retained, &mut lines);
        self.section("Unavailable:", CleanupState::Unavailable, &mut lines);
        let mut skipped = BTreeSet::new();
        for status in self.stores.iter().filter(|s| s.is_skipped()) {
            let what = match status.category {
                Some(category) => format!("{}, {}", status.store.describe(), category.label()),
                None => status.store.describe(),
            };
            let reason = match status.reason.as_str() {
                "" => "not inspected",
                reason => reason,
            };
            skipped.insert(format!("  - {}: {}", printable(&what), printable(reason)));
        }
        if !skipped.is_empty() {
            lines.push("Skipped:".into());
            lines.extend(skipped);
        }
        let sum = self.totals();
        if sum.eligible > 0 {
            lines.push(format!(
                "To remove: {} item(s), {}.",
                sum.eligible,
                totals(&sum.eligible_bytes)
            ));
        }
        if sum.retained > 0 {
            lines.push(format!(
                "Retained: {} item(s), {}.",
                sum.retained,
                totals(&sum.retained_bytes)
            ));
        }
        lines.join("\n")
    }

    /// One line for each entry `preview` proposed, then the totals over the
    /// whole plan. Entries the preview already showed as kept are only
    /// counted.
    pub fn render_results(&self, preview: &CleanupReport) -> Vec<ResultLine> {
        let proposed: BTreeSet<_> = preview
            .items
            .iter()
            .filter(|i| i.state == CleanupState::Eligible)
            .map(|i| &i.id)
            .collect();
        let mut lines: Vec<ResultLine> = self
            .items
            .iter()
            .filter(|i| proposed.contains(&i.id))
            .map(|item| {
                let state = match item.state {
                    CleanupState::Deleted => "deleted",
                    CleanupState::AlreadyAbsent => "already absent",
                    CleanupState::Failed => "failed",
                    CleanupState::Unavailable | CleanupState::Unknown => "skipped",
                    CleanupState::Retained | CleanupState::Eligible => "retained",
                };
                ResultLine {
                    failed: item.state == CleanupState::Failed,
                    text: format!("{state}: {}", entry(item)),
                }
            })
            .collect();
        let sum = self.totals();
        let mut text = format!(
            "Deleted {}, retained {}, skipped {}, failed {}",
            sum.deleted, sum.retained, sum.skipped, sum.failed
        );
        if sum.already_absent > 0 {
            text.push_str(&format!(", already absent {}", sum.already_absent));
        }
        if sum.deleted > 0 {
            text.push_str(&format!("; {}", totals(&sum.deleted_bytes)));
        }
        lines.push(ResultLine {
            failed: false,
            text: format!("{text}."),
        });
        lines
    }
}
