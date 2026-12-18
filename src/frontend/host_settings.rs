//! Presentation shared by the host-settings tables. No inspection or policy lives here.
use crate::data::host_settings_recovery::{ExclusionsView, SizesView};
use crate::data::host_settings_report::{display_size, SizeRow, SizeRowKind};

/// Paths are shown in full, with controls escaped so a filename cannot draw terminal UI.
pub(crate) fn path(path: &str) -> String {
    let mut escaped = String::new();
    for ch in path.chars() {
        if ch == '\\'
            || ch.is_control()
            || crate::frontend::render_helpers::is_format_or_line_separator(ch)
        {
            escaped.extend(ch.escape_default());
        } else {
            escaped.push(ch);
        }
    }
    format!("~/{escaped}")
}

fn size_cell(row: &SizeRow) -> String {
    format!(
        "{}{}",
        if row.complete { "" } else { "at least " },
        display_size(row.bytes)
    )
}

fn row_path(row: &SizeRow) -> String {
    format!(
        "{}{}",
        path(&row.path),
        if row.kind == SizeRowKind::Directory {
            "/"
        } else {
            ""
        }
    )
}

fn pad_right(text: &str, width: usize) -> String {
    use unicode_width::UnicodeWidthStr;
    format!("{text}{}", " ".repeat(width.saturating_sub(text.width())))
}

fn pad_left(text: &str, width: usize) -> String {
    use unicode_width::UnicodeWidthStr;
    format!("{}{text}", " ".repeat(width.saturating_sub(text.width())))
}

/// One row per file or folder: size and entry count in aligned columns, then
/// the full path (folders end in `/`) and the proposed marker.
pub(crate) fn sizes_rows(view: &SizesView) -> Vec<String> {
    use unicode_width::UnicodeWidthStr;
    let rows = &view.inventory.rows;
    let sizes: Vec<String> = rows.iter().map(size_cell).collect();
    let entries: Vec<String> = rows
        .iter()
        .map(|row| crate::command::prompts::entries_text(row.entries))
        .collect();
    let size_w = sizes.iter().map(|s| s.width()).max().unwrap_or(0);
    let entries_w = entries.iter().map(|s| s.width()).max().unwrap_or(0);
    rows.iter()
        .enumerate()
        .map(|(i, row)| {
            format!(
                "{}  {}  {}{}",
                pad_left(&sizes[i], size_w),
                pad_right(&entries[i], entries_w),
                row_path(row),
                if view.proposed.contains(&i) {
                    "  [proposed exclusion]"
                } else {
                    ""
                }
            )
        })
        .collect()
}

/// The largest files seen below this level: a size column and the path.
pub(crate) fn sizes_tail(view: &SizesView) -> Vec<String> {
    use unicode_width::UnicodeWidthStr;
    let files = &view.inventory.largest_files;
    if files.is_empty() {
        return vec![];
    }
    let sizes: Vec<String> = files.iter().map(size_cell).collect();
    let size_w = sizes.iter().map(|s| s.width()).max().unwrap_or(0);
    std::iter::once("Largest files seen below this level:".into())
        .chain(
            files
                .iter()
                .zip(&sizes)
                .map(|(row, size)| format!("{}  {}", pad_left(size, size_w), row_path(row))),
        )
        .collect()
}

pub(crate) fn exclusion_rows(view: &ExclusionsView) -> Vec<String> {
    view.entries
        .iter()
        .map(|entry| {
            format!(
                "{}  ({}){}",
                path(&entry.path),
                entry.origin,
                if entry.proposed { "  [proposed]" } else { "" }
            )
        })
        .collect()
}

pub(crate) fn remaining(view: &ExclusionsView) -> String {
    view.remaining
        .as_ref()
        .map(|usage| {
            format!(
                "Estimated remaining: {} — {}",
                path(&usage.root),
                crate::command::prompts::usage_text(usage)
            )
        })
        .unwrap_or_default()
}

/// The human unattended refusal keeps the report's explicit observation status too.
/// The command supplies the refusal and all remedies; this only lays out its counts.
pub(crate) fn observations(code: &str, details: Option<&serde_json::Value>) -> Option<String> {
    if code != crate::data::host_settings_report::HOST_SETTINGS_BUDGET_EXCEEDED {
        return None;
    }
    let usage: crate::data::host_settings_recovery::RootUsage =
        serde_json::from_value(details?.clone()).ok()?;
    Some(format!(
        "Observed ({}): {} — {}",
        if usage.complete {
            "complete"
        } else {
            "partial; lower bounds"
        },
        path(&usage.root),
        crate::command::prompts::usage_text(&usage)
    ))
}

#[cfg(test)]
pub(crate) mod fixtures {
    use crate::data::{host_settings_recovery::*, host_settings_report::*};
    pub fn inventory() -> SizeInventory {
        SizeInventory {
            path: ".codex".into(),
            rows: vec![
                SizeRow {
                    path: ".codex/plugins".into(),
                    kind: SizeRowKind::Directory,
                    bytes: 8000,
                    entries: 1234,
                    complete: false,
                },
                SizeRow {
                    path: ".codex/AGENTS.md".into(),
                    kind: SizeRowKind::File,
                    bytes: 40,
                    entries: 1,
                    complete: true,
                },
            ],
            rows_omitted: 3,
            largest_files: vec![SizeRow {
                path: format!(".codex/plugins/{}\n\u{1b}[2J", "long-".repeat(30)),
                kind: SizeRowKind::File,
                bytes: 8000,
                entries: 1,
                complete: false,
            }],
            total_bytes: 8040,
            total_entries: 1235,
            complete: false,
            stopped: Some(InventoryStop::Deadline),
        }
    }
    pub fn sizes() -> SizesView {
        crate::command::prompts::host_settings_sizes(&inventory(), &[], false, None)
    }
    pub fn exclusions() -> ExclusionsView {
        crate::command::prompts::host_settings_exclusions(
            "codex",
            vec![ExclusionEntry {
                path: ".codex/plugins".into(),
                origin: crate::data::config::host_settings::PolicySource::ThisLaunch,
                proposed: true,
            }],
            Some(RootUsage {
                root: ".codex".into(),
                bytes: 40,
                entries: 1,
                complete: true,
            }),
        )
    }
    pub fn stages() -> Vec<HostSettingsRecoveryPrompt> {
        use crate::command::prompts::*;
        use crate::data::config::host_settings::*;
        let policy = HostCopyPolicy::builtin_default("codex")
            .adjusted(
                &HostCopyAdjustment {
                    max_bytes: Some(4096),
                    ..Default::default()
                },
                &[".codex".into()],
            )
            .unwrap();
        let failure = HostSettingsBudgetExceeded {
            agent: "codex".into(),
            root: ".codex".into(),
            dimension: BudgetDimension::Bytes,
            limit: policy.max_bytes().value,
            limit_key: policy.max_bytes().key.clone(),
            limit_source: policy.max_bytes().source,
            observed_bytes: 8040,
            observed_entries: 1235,
            observations_complete: false,
            crossing_path: ".codex/plugins/blob".into(),
            policy: policy.clone(),
        };
        vec![
            HostSettingsRecoveryPrompt::Overview(Box::new(host_settings_overview(OverviewInput {
                failure: &failure,
                policy: &policy,
                configured: &policy,
                root_count: 1,
                roots: vec![RootUsage {
                    root: ".codex".into(),
                    bytes: 8040,
                    entries: 1235,
                    complete: false,
                }],
                pending: &HostCopyAdjustment::default(),
                estimate: None,
                unavailable: vec![
                    (OverviewAction::RetryOnce, NO_PENDING_CHANGES.into()),
                    (OverviewAction::SaveAndRetry, NO_PENDING_CHANGES.into()),
                ],
                notice: None,
            }))),
            HostSettingsRecoveryPrompt::Sizes(sizes()),
            HostSettingsRecoveryPrompt::Limit(host_settings_limit(
                BudgetDimension::Bytes,
                policy.max_bytes(),
                8192,
                true,
                Some(RejectedInput {
                    text: "256oops".into(),
                    reason: "Use a binary size unit".into(),
                }),
            )),
            HostSettingsRecoveryPrompt::Exclusions(exclusions()),
            {
                let (prompt, rejected) = host_settings_exclude_path(
                    &[".codex".into()],
                    Some(RejectedInput {
                        text: "../outside".into(),
                        reason: "Outside the settings roots".into(),
                    }),
                );
                HostSettingsRecoveryPrompt::ExcludePath(prompt, rejected)
            },
            HostSettingsRecoveryPrompt::SaveScope(host_settings_save_scope(
                "codex",
                &[HostCopyScopeOption {
                    scope: HostCopySaveScope::Global,
                    path: "/private/home/.awman/config.json".into(),
                    masked_by: vec![(
                        "agents.hostSettings.overrides.codex.maxBytes".into(),
                        crate::data::config::Layer::Repo,
                    )],
                }],
            )),
            HostSettingsRecoveryPrompt::SaveConfirm(host_settings_save_confirm(
                &HostCopySavePreview {
                    scope: HostCopySaveScope::Global,
                    path: "/private/home/.awman/config.json".into(),
                    writes: vec![(
                        "agents.hostSettings.overrides.codex.maxBytes".into(),
                        "256MiB".into(),
                    )],
                    masked_by: vec![],
                },
            )),
        ]
    }
}
