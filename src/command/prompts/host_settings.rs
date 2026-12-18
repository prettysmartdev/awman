//! The words of host-settings budget recovery (WI 0165, cli.md "Host
//! settings copy budgets and recovery"): the overview and its keyed choices,
//! the size view, the two limit questions, the exclusion list and path
//! question, and the save scope and review.
//!
//! Every interpolated path goes through `display_path`, which replaces
//! control characters, so a hostile file name can neither fake a line nor
//! start a terminal sequence. Nothing here validates or decides: the
//! recovery flow (`launch::host_settings_recovery`) does, and hands these
//! builders the facts to word.

use crate::data::config::host_settings::{
    HostCopyAdjustment, HostCopyPolicy, HostCopySavePreview, HostCopySaveScope,
    HostCopyScopeOption, HostExcludeError, HostExcludePath, PolicyValue,
};
use crate::data::config::units::Size;
use crate::data::host_settings_recovery::{
    ExclusionEntry, ExclusionsActionKind, ExclusionsView, LimitQuestion, OverviewAction,
    RecoveryOverview, RejectedInput, RootUsage, SizesActionKind, SizesView,
};
use crate::data::host_settings_report::{
    display_path, display_size, BudgetDimension, HostSettingsBudgetExceeded, InventoryStop,
    SizeInventory,
};
use crate::data::message::UserMessage;
use crate::data::prompt::{Choice, Prompt, TextPrompt};

/// The fixed warning every exclusion question carries (cli.md).
pub const HOST_SETTINGS_EXCLUSION_WARNING: &str = "Excluded paths are not copied into the session. They may hold plugins, credentials or permission rules; awman cannot tell. Nothing is deleted from your computer.";

/// What Esc is called on the size and exclusion views: it returns to the
/// overview.
pub const HOST_SETTINGS_DONE_LABEL: &str = "Done";

/// One line of untrusted text, safe to show.
fn clean(text: &str) -> String {
    text.chars()
        .map(|c| if c.is_control() { '\u{FFFD}' } else { c })
        .collect()
}

/// `1234567` → `1,234,567`.
pub fn thousands(n: u64) -> String {
    let digits = n.to_string();
    let mut out = String::new();
    for (i, ch) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(ch);
    }
    out
}

/// A byte limit in its configuration spelling (`128MiB`), or bytes.
pub fn limit_spelling(bytes: u64) -> String {
    Size::from_bytes_exact(bytes)
        .map(|size| size.as_str().to_owned())
        .unwrap_or_else(|| format!("{bytes} bytes"))
}

fn value_line(label: &str, value: &str, policy: &PolicyValue<impl Sized>) -> String {
    format!("{label}: {value} ({}, {})", policy.key, policy.source)
}

/// The facts the overview words.
pub struct OverviewInput<'a> {
    pub failure: &'a HostSettingsBudgetExceeded,
    /// The policy the failed attempt ran with.
    pub policy: &'a HostCopyPolicy,
    /// The configuration-resolved policy the pending changes adjust.
    pub configured: &'a HostCopyPolicy,
    /// Deduplicated seed roots declared by the agent, including unmeasured roots.
    pub root_count: usize,
    pub roots: Vec<RootUsage>,
    pub pending: &'a HostCopyAdjustment,
    /// An estimate of the copy under the pending changes, when an
    /// inventory covers it.
    pub estimate: Option<RootUsage>,
    /// Choices that are not offered now, with the reason.
    pub unavailable: Vec<(OverviewAction, String)>,
    pub notice: Option<UserMessage>,
}

/// The one sentence that names the failure, shared by the overview and the
/// unattended refusal.
pub fn host_settings_failure_sentence(failure: &HostSettingsBudgetExceeded) -> String {
    let what = format!(
        "{} host settings ({})",
        clean(&failure.agent),
        display_path(&failure.root)
    );
    match failure.dimension {
        BudgetDimension::Bytes => format!(
            "{what} are larger than the {} copy limit ({}, {}).",
            limit_spelling(failure.limit),
            failure.limit_key,
            failure.limit_source
        ),
        BudgetDimension::Entries => format!(
            "{what} have more than the {}-entry copy limit ({}, {}).",
            thousands(failure.limit),
            failure.limit_key,
            failure.limit_source
        ),
    }
}

/// `1 path`, `3 paths`.
pub fn paths_text(n: usize) -> String {
    if n == 1 {
        "1 path".to_string()
    } else {
        format!("{n} paths")
    }
}

/// `1 entry`, `2,210 entries`.
pub fn entries_text(n: u64) -> String {
    if n == 1 {
        "1 entry".to_string()
    } else {
        format!("{} entries", thousands(n))
    }
}

/// `at least 129.0 MiB in 2,210 entries` / `33.4 MiB in 812 entries`.
pub fn usage_text(usage: &RootUsage) -> String {
    format!(
        "{}{} in {}",
        if usage.complete { "" } else { "at least " },
        display_size(usage.bytes),
        entries_text(usage.entries)
    )
}

/// The overview: the refusal facts, each root's observed size, the
/// effective limits and exclusions with their layers, the pending changes,
/// and the keyed choices (cli.md table, in its order).
pub fn host_settings_overview(input: OverviewInput<'_>) -> RecoveryOverview {
    let failure = input.failure;
    let policy = input.policy;
    let mut lines = vec![
        host_settings_failure_sentence(failure),
        "awman copies the selected settings into each session and refuses a partial copy."
            .to_string(),
        format!(
            "Counting stopped at {}; that is where the limit was reached, not necessarily what uses the space.",
            display_path(&failure.crossing_path)
        ),
        String::new(),
        "Observed:".to_string(),
    ];
    for root in &input.roots {
        lines.push(format!(
            "  {}  {}",
            display_path(&root.root),
            usage_text(root)
        ));
    }
    if input.root_count > 1 {
        let mut bytes = 0u64;
        let mut entries = 0u64;
        let mut complete = input.roots.len() == input.root_count;
        for root in &input.roots {
            complete &= root.complete
                && bytes.checked_add(root.bytes).is_some()
                && entries.checked_add(root.entries).is_some();
            bytes = bytes.saturating_add(root.bytes);
            entries = entries.saturating_add(root.entries);
        }
        lines.push(format!(
            "Observed across roots ({} of {}): {}{} in {}.",
            input.roots.len(),
            input.root_count,
            if complete { "" } else { "at least " },
            display_size(bytes),
            entries_text(entries),
        ));
    }
    if let Some(planning) = host_settings_disk_budget(
        input.root_count,
        input
            .pending
            .max_bytes
            .unwrap_or(input.configured.max_bytes().value),
    ) {
        lines.push(planning);
    }
    lines.push(String::new());
    lines.push(value_line(
        "Size limit",
        &limit_spelling(policy.max_bytes().value),
        policy.max_bytes(),
    ));
    lines.push(value_line(
        "Entry limit",
        &thousands(policy.max_entries().value),
        policy.max_entries(),
    ));
    let exclude = policy.exclude();
    if exclude.value.is_empty() {
        lines.push(format!("Left out: nothing ({})", exclude.key));
    } else {
        lines.push(format!("Left out ({}, {}):", exclude.key, exclude.source));
        for path in &exclude.value {
            lines.push(format!("  {}", display_path(path.as_str())));
        }
    }
    lines.push(String::new());
    lines.extend(pending_lines(
        input.pending,
        input.configured,
        input.estimate.as_ref(),
    ));
    let all = [
        (
            OverviewAction::ShowSizes,
            's',
            "Show what uses the space".to_string(),
        ),
        (
            OverviewAction::ChangeLimits,
            'l',
            "Change the limits".to_string(),
        ),
        (
            OverviewAction::ChooseExclusions,
            'x',
            "Choose paths to leave out".to_string(),
        ),
        (
            OverviewAction::RetryOnce,
            'o',
            "Retry once with these changes".to_string(),
        ),
        (
            OverviewAction::SaveAndRetry,
            'v',
            format!("Save for {} and retry", clean(&failure.agent)),
        ),
        (
            OverviewAction::RetryUnchanged,
            'r',
            "Retry without changes".to_string(),
        ),
    ];
    let choices = all
        .into_iter()
        .filter(|(action, _, _)| !input.unavailable.iter().any(|(a, _)| a == action))
        .map(|(action, key, label)| Choice::new(key, label, action))
        .collect();
    RecoveryOverview {
        prompt: Prompt::new(
            format!(
                "{} host settings are over the copy limit",
                clean(&failure.agent)
            ),
            lines.join("\n"),
            choices,
            Some(OverviewAction::Cancel),
        ),
        unavailable: input.unavailable,
        failure: failure.clone(),
        roots: input.roots,
        pending: input.pending.clone(),
        notice: input.notice,
    }
}

/// File-byte planning only: the copy budget remains per seed root.
pub fn host_settings_disk_budget(root_count: usize, max_bytes: u64) -> Option<String> {
    if root_count <= 1 {
        return None;
    }
    let total = u64::try_from(root_count)
        .ok()
        .and_then(|roots| max_bytes.checked_mul(roots));
    let bound = match total {
        Some(total) => format!(
            "Across {root_count} settings roots, this permits up to {} of selected host-file data per launch.",
            limit_spelling(total),
        ),
        None => format!(
            "The byte budget applies separately to {root_count} settings roots; their combined bound is too large to display.",
        ),
    };
    Some(format!(
        "{bound} Generated files and temporary disk overhead are additional."
    ))
}

/// The pending changes and their consequence, or `Pending changes: none`.
fn pending_lines(
    pending: &HostCopyAdjustment,
    policy: &HostCopyPolicy,
    estimate: Option<&RootUsage>,
) -> Vec<String> {
    if pending.is_empty() {
        return vec!["Pending changes: none".into()];
    }
    let mut lines = vec!["Pending changes (this launch until saved):".to_string()];
    if let Some(bytes) = pending.max_bytes {
        lines.push(format!(
            "  size limit {} → {}",
            limit_spelling(policy.max_bytes().value),
            limit_spelling(bytes)
        ));
    }
    if let Some(entries) = pending.max_entries {
        lines.push(format!(
            "  entry limit {} → {}",
            thousands(policy.max_entries().value),
            thousands(entries)
        ));
    }
    if let Some(exclude) = &pending.exclude {
        if exclude.is_empty() {
            lines.push("  leave out nothing".into());
        } else {
            lines.push(format!("  leave out {}:", paths_text(exclude.len())));
            for path in exclude {
                lines.push(format!("    {}", display_path(path.as_str())));
            }
        }
    }
    if let Some(bytes) = pending.max_bytes {
        lines.push(format!(
            "Up to {} is copied for each settings root on every launch of this agent{}.",
            limit_spelling(bytes),
            match estimate {
                Some(usage) => format!("; this copy is estimated at {}", usage_text(usage)),
                None => String::new(),
            }
        ));
    } else if let Some(usage) = estimate {
        lines.push(format!("The copy is estimated at {}.", usage_text(usage)));
    }
    lines
}

/// The overview as one block of text: the previous action's result, the
/// facts, and the choices that are not offered with their reasons. For a
/// frontend that shows the overview as a keyed question with a body.
pub fn host_settings_overview_text(overview: &RecoveryOverview) -> String {
    let mut text = String::new();
    if let Some(notice) = &overview.notice {
        text.push_str(&clean(&notice.text));
        text.push_str("\n\n");
    }
    text.push_str(&overview.prompt.body);
    if !overview.unavailable.is_empty() {
        text.push('\n');
        for (action, reason) in &overview.unavailable {
            text.push_str(&format!("\n{}: {reason}", unavailable_label(*action)));
        }
    }
    text
}

fn unavailable_label(action: OverviewAction) -> &'static str {
    match action {
        OverviewAction::ShowSizes => "Show what uses the space",
        OverviewAction::ChangeLimits => "Change the limits",
        OverviewAction::ChooseExclusions => "Choose paths to leave out",
        OverviewAction::RetryOnce => "Retry once",
        OverviewAction::SaveAndRetry => "Save and retry",
        OverviewAction::RetryUnchanged => "Retry without changes",
        OverviewAction::Cancel => "Cancel",
    }
}

/// The reason `o` and `v` are not offered without pending changes.
pub const NO_PENDING_CHANGES: &str = "unavailable until a limit or the left-out paths change";
/// The reason `v` is not offered to a caller that may not write config.
pub const SAVE_NOT_PERMITTED: &str = "unavailable: this launch cannot save configuration";
/// The reason `v` is not offered when no file can hold the change.
pub const NO_SAVE_SCOPE: &str = "unavailable: no configuration file can hold this agent's setting";
/// After leaving the save question or review without saving.
pub const NOTHING_SAVED: &str =
    "Nothing was saved. The pending changes are kept: retry once with them, or save them.";
/// Before the overview that follows a retry still over a limit.
pub const RETRY_REFUSED: &str =
    "The retry was refused too: the settings are still over a limit. The figures below are from that retry; your pending changes are kept.";

pub fn host_settings_measuring(level: &str) -> crate::data::dialog::ReviewRequest {
    let mut review = crate::data::dialog::ReviewRequest::new(
        format!("Measuring {}…", display_path(level)),
        String::new(),
        vec![],
        vec![],
        "Stop measuring and go back".into(),
    );
    review.auto_close = true;
    review
}

/// One directory level of the selected settings, largest first.
pub fn host_settings_sizes(
    inventory: &SizeInventory,
    proposed: &[usize],
    can_go_up: bool,
    notice: Option<&str>,
) -> SizesView {
    let mut heading = String::new();
    if let Some(notice) = notice {
        heading.push_str(&clean(notice));
        heading.push('\n');
    }
    if inventory.complete {
        heading.push_str(&format!(
            "Total: {} in {}.",
            display_size(inventory.total_bytes),
            entries_text(inventory.total_entries)
        ));
    } else {
        heading.push_str("Partial: sizes are lower bounds");
        if let Some(stop) = inventory.stopped {
            heading.push_str(&format!(" ({})", stop_reason(stop)));
        }
        heading.push('.');
    }
    if inventory.rows_omitted > 0 {
        heading.push_str(&format!(
            " {} smaller rows are not shown.",
            thousands(inventory.rows_omitted)
        ));
    }
    let open_rows: Vec<_> = inventory
        .rows
        .iter()
        .enumerate()
        .filter_map(|(index, row)| {
            (row.kind == crate::data::host_settings_report::SizeRowKind::Directory).then_some(index)
        })
        .collect();
    let mut actions = Vec::new();
    if !open_rows.is_empty() {
        actions.push(('o', "Open folder".to_string(), SizesActionKind::Open));
    }
    if !inventory.rows.is_empty() {
        actions.push((
            'x',
            "Leave out / keep".to_string(),
            SizesActionKind::ToggleExclude,
        ));
    }
    if can_go_up {
        actions.push(('u', "Up".to_string(), SizesActionKind::Up));
    }
    SizesView {
        title: format!("What uses the space in {}", display_path(&inventory.path)),
        heading,
        inventory: inventory.clone(),
        proposed: proposed.to_vec(),
        open_rows,
        can_go_up,
        actions,
        dismiss_label: HOST_SETTINGS_DONE_LABEL.into(),
    }
}

fn stop_reason(stop: InventoryStop) -> &'static str {
    match stop {
        InventoryStop::Entries => "too many entries to count",
        InventoryStop::Depth => "folders nested too deeply to count",
        InventoryStop::Deadline => "counting took too long",
        InventoryStop::Cancelled => "counting was interrupted",
        InventoryStop::Unreadable => "some entries could not be read",
        InventoryStop::Unsupported => "sizes cannot be measured on this platform",
    }
}

/// One limit question: the current value and its layer, a suggestion, and
/// what an empty answer means (always the current value). A rejected answer
/// is asked again quoting the typed text and the reason.
pub fn host_settings_limit(
    dimension: BudgetDimension,
    current: &PolicyValue<u64>,
    suggestion: u64,
    provisional: bool,
    rejected: Option<RejectedInput>,
) -> LimitQuestion {
    let (title, now, suggested, example) = match dimension {
        BudgetDimension::Bytes => (
            "Size limit",
            limit_spelling(current.value),
            limit_spelling(suggestion),
            "a size such as 256MiB or 2GiB",
        ),
        BudgetDimension::Entries => (
            "Entry limit",
            thousands(current.value),
            thousands(suggestion),
            "a whole number such as 10000",
        ),
    };
    let mut body = Vec::new();
    if let Some(rejected) = &rejected {
        body.push(format!(
            "{} was not accepted: {}",
            clean(&rejected.text),
            clean(&rejected.reason)
        ));
    }
    body.push(format!(
        "Current: {now} ({}, {}).",
        current.key, current.source
    ));
    if current.value == dimension.maximum() {
        body.push(format!("The maximum is {now}. If this limit is exceeded, review paths to leave out or reduce the source before retrying."));
    } else if suggestion == current.value {
        body.push(format!(
            "Suggested: keep {now}; this limit was not exceeded."
        ));
    } else {
        body.push(format!(
            "Suggested: {suggested}{}.",
            if provisional {
                " (provisional: the sizes seen so far are lower bounds)"
            } else {
                ""
            }
        ));
    }
    body.push(format!("Enter {example}; an empty answer keeps {now}."));
    // An empty answer always keeps the current value, also after a rejected
    // answer: the rejected text is quoted above (and a text box may open on
    // it), but Enter never resubmits it.
    let default = match dimension {
        BudgetDimension::Bytes => now,
        BudgetDimension::Entries => current.value.to_string(),
    };
    LimitQuestion {
        dimension,
        prompt: TextPrompt::new(title, body.join("\n"), Some(default)),
        rejected,
    }
}

/// The whole resulting exclusion list, with each entry's layer.
pub fn host_settings_exclusions(
    agent: &str,
    entries: Vec<ExclusionEntry>,
    remaining: Option<RootUsage>,
) -> ExclusionsView {
    let mut actions = vec![('a', "Add a path".to_string(), ExclusionsActionKind::Add)];
    if !entries.is_empty() {
        actions.push((
            'd',
            "Remove an entry".to_string(),
            ExclusionsActionKind::Remove,
        ));
    }
    let entries = entries
        .into_iter()
        .map(|entry| ExclusionEntry {
            path: clean(&entry.path),
            ..entry
        })
        .collect();
    ExclusionsView {
        title: format!("Paths to leave out for {}", clean(agent)),
        warning: HOST_SETTINGS_EXCLUSION_WARNING.into(),
        entries,
        remaining,
        actions,
        dismiss_label: HOST_SETTINGS_DONE_LABEL.into(),
    }
}

/// Why a typed path cannot be left out, in the words of the path question.
pub fn exclusion_input_problem(error: &HostExcludeError) -> String {
    use HostExcludeError as E;
    match error {
        E::Empty => "enter a path".into(),
        E::Absolute { .. } => {
            "enter it relative to your home folder (such as .codex/cache), not as an absolute path"
                .into()
        }
        E::Component { .. } => "a path cannot contain . or .. or an empty part".into(),
        E::Backslash { .. } => "use / between folders, not a backslash".into(),
        E::Control { .. } => "the path contains control characters".into(),
        E::Comma { .. } => "a path cannot contain a comma".into(),
        E::Whitespace { .. } => "remove the spaces before or after the path".into(),
        E::Pattern { .. } => "patterns such as * are not supported; enter a literal path".into(),
        E::TooLong { .. } => format!(
            "the path is longer than {} bytes",
            HostExcludePath::MAX_BYTES
        ),
        other => clean(&other.to_string()),
    }
}

/// The path question: a HOME-relative file or folder under one of the
/// agent's settings roots.
pub fn host_settings_exclude_path(
    roots: &[String],
    rejected: Option<RejectedInput>,
) -> (TextPrompt, Option<RejectedInput>) {
    let mut body = Vec::new();
    if let Some(rejected) = &rejected {
        body.push(format!(
            "{} was not accepted: {}",
            clean(&rejected.text),
            clean(&rejected.reason)
        ));
    }
    let shown: Vec<String> = roots.iter().map(|root| display_path(root)).collect();
    body.push(format!(
        "Enter a file or folder relative to your home folder, at or below {}, for example {}/cache. A folder leaves out everything in it. An empty answer goes back to the list.",
        shown.join(" or "),
        roots.first().map_or_else(|| ".agent".to_string(), |root| clean(root))
    ));
    body.push(HOST_SETTINGS_EXCLUSION_WARNING.into());
    (
        // No default: an empty answer goes back to the list and never
        // resubmits a rejected path. A text box may open on the rejected text.
        TextPrompt::new("Leave out a path", body.join("\n"), None),
        rejected,
    )
}

fn scope_key(scope: HostCopySaveScope) -> char {
    match scope {
        HostCopySaveScope::Global => 'g',
        HostCopySaveScope::Repo => 'r',
        HostCopySaveScope::Project => 'p',
    }
}

fn scope_name(scope: HostCopySaveScope) -> &'static str {
    match scope {
        HostCopySaveScope::Global => "Global config",
        HostCopySaveScope::Repo => "This repository",
        HostCopySaveScope::Project => "The named project",
    }
}

/// Where to save; `None` (Back, or Esc) returns to the overview.
pub fn host_settings_save_scope(
    agent: &str,
    options: &[HostCopyScopeOption],
) -> Prompt<Option<HostCopySaveScope>> {
    let mut choices: Vec<Choice<Option<HostCopySaveScope>>> = options
        .iter()
        .map(|option| {
            let mut label = format!(
                "{} — {}",
                scope_name(option.scope),
                clean(&option.path.display().to_string())
            );
            if let Some(layer) = option.masked_by.iter().map(|(_, layer)| *layer).max() {
                label.push_str(&format!(" (overridden by {})", layer.as_str()));
            }
            Choice::new(scope_key(option.scope), label, Some(option.scope))
        })
        .collect();
    choices.push(Choice::new('b', "Back", None));
    Prompt::new(
        format!("Save for {}", clean(agent)),
        format!(
            "Where should awman save {}'s host-settings copy settings? Only agents.hostSettings.overrides.{} is written.",
            clean(agent),
            clean(agent)
        ),
        choices,
        Some(None),
    )
}

/// The review of the exact write: Enter saves; `n` or Esc returns without
/// writing.
pub fn host_settings_save_confirm(preview: &HostCopySavePreview) -> Prompt<bool> {
    let mut lines = vec![format!(
        "File: {}",
        clean(&preview.path.display().to_string())
    )];
    lines.push(String::new());
    for (key, value) in &preview.writes {
        lines.push(format!("  {key} = {}", clean(value)));
    }
    if !preview.masked_by.is_empty() {
        lines.push(String::new());
        for (key, layer) in &preview.masked_by {
            lines.push(format!(
                "{key} is also set in the {} config, which takes precedence on later launches.",
                layer.as_str()
            ));
        }
    }
    Prompt::new(
        "Save these settings?",
        lines.join("\n"),
        vec![
            Choice::new('\n', "Save and retry", true),
            Choice::new('n', "Back without saving", false),
        ],
        Some(false),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::data::config::effective::Layer;
    use crate::data::config::host_settings::{HostExcludePath, PolicySource};
    use crate::data::host_settings_report::{SizeRow, SizeRowKind};

    fn failure(policy: &HostCopyPolicy) -> HostSettingsBudgetExceeded {
        HostSettingsBudgetExceeded {
            agent: "codex".into(),
            root: ".codex".into(),
            dimension: BudgetDimension::Bytes,
            limit: policy.max_bytes().value,
            limit_key: policy.max_bytes().key.clone(),
            limit_source: policy.max_bytes().source,
            observed_bytes: 134_218_000,
            observed_entries: 2210,
            observations_complete: false,
            crossing_path: ".codex/skills/a\u{1b}[2Jb".into(),
            policy: policy.clone(),
        }
    }

    fn overview(
        pending: HostCopyAdjustment,
        unavailable: Vec<(OverviewAction, String)>,
    ) -> RecoveryOverview {
        let policy = HostCopyPolicy::builtin_default("codex");
        let failure = failure(&policy);
        host_settings_overview(OverviewInput {
            failure: &failure,
            policy: &policy,
            configured: &policy,
            root_count: 1,
            roots: vec![RootUsage {
                root: ".codex".into(),
                bytes: failure.observed_bytes,
                entries: failure.observed_entries,
                complete: false,
            }],
            pending: &pending,
            estimate: None,
            unavailable,
            notice: None,
        })
    }

    #[test]
    fn multiple_seed_roots_show_the_proposed_aggregate_budget_and_honest_observations() {
        let policy = HostCopyPolicy::builtin_default("future");
        let failure = failure(&policy);
        let pending = HostCopyAdjustment {
            max_bytes: Some(256 << 20),
            ..Default::default()
        };
        for count in [1, 2] {
            let roots = [
                RootUsage {
                    root: ".future-a".into(),
                    bytes: 1 << 20,
                    entries: 2,
                    complete: true,
                },
                RootUsage {
                    root: ".future-b".into(),
                    bytes: 2 << 20,
                    entries: 3,
                    complete: true,
                },
            ];
            let view = host_settings_overview(OverviewInput {
                failure: &failure,
                policy: &policy,
                configured: &policy,
                root_count: 2,
                roots: roots[..count].to_vec(),
                pending: &pending,
                estimate: None,
                unavailable: vec![],
                notice: None,
            });
            assert!(view
                .prompt
                .body
                .contains("up to 512MiB of selected host-file data per launch"));
            assert!(view
                .prompt
                .body
                .contains("Generated files and temporary disk overhead are additional"));
            let observed = view
                .prompt
                .body
                .lines()
                .find(|line| line.starts_with("Observed across roots"))
                .unwrap();
            if count == 1 {
                assert!(
                    observed.contains("(1 of 2): at least 1.0 MiB in 2 entries"),
                    "{observed}"
                );
            } else {
                assert!(
                    observed.contains("(2 of 2): 3.0 MiB in 5 entries"),
                    "{observed}"
                );
            }
        }
        assert!(host_settings_disk_budget(1, 256 << 20).is_none());
        assert!(host_settings_disk_budget(2, u64::MAX)
            .unwrap()
            .contains("too large to display"));
    }

    #[test]
    fn overview_keys_follow_the_table_and_dismissal_cancels() {
        let all = overview(
            HostCopyAdjustment {
                max_bytes: Some(256 << 20),
                ..Default::default()
            },
            vec![],
        );
        assert_eq!(all.prompt.keys(), vec!['s', 'l', 'x', 'o', 'v', 'r']);
        assert_eq!(all.prompt.default_on_dismiss, Some(OverviewAction::Cancel));
        assert_eq!(
            crate::command::prompts::dismiss_label(&all.prompt),
            "Cancel"
        );
        let body = &all.prompt.body;
        assert!(
            body.contains("128MiB copy limit (agents.hostSettings.maxBytes, default)"),
            "{body}"
        );
        assert!(
            body.contains("at least 128.0 MiB in 2,210 entries"),
            "{body}"
        );
        assert!(body.contains("size limit 128MiB → 256MiB"), "{body}");
        assert!(
            body.contains("Up to 256MiB is copied for each settings root"),
            "{body}"
        );
        assert!(
            !body.contains('\u{1b}'),
            "control characters are replaced: {body}"
        );

        let none = overview(
            HostCopyAdjustment::default(),
            vec![
                (OverviewAction::RetryOnce, NO_PENDING_CHANGES.into()),
                (OverviewAction::SaveAndRetry, NO_PENDING_CHANGES.into()),
            ],
        );
        assert_eq!(none.prompt.keys(), vec!['s', 'l', 'x', 'r']);
        assert!(none.prompt.body.contains("Pending changes: none"));
        let text = host_settings_overview_text(&none);
        assert!(text.contains("Retry once: unavailable until"), "{text}");
    }

    #[test]
    fn sizes_mark_partial_inventories_and_never_preselect() {
        let inventory = SizeInventory {
            path: ".codex".into(),
            rows: vec![SizeRow {
                path: ".codex/plugins".into(),
                kind: SizeRowKind::Directory,
                bytes: 1 << 20,
                entries: 3,
                complete: false,
            }],
            rows_omitted: 0,
            largest_files: vec![],
            total_bytes: 1 << 20,
            total_entries: 3,
            complete: false,
            stopped: Some(InventoryStop::Deadline),
        };
        let view = host_settings_sizes(&inventory, &[], false, None);
        assert!(view.heading.starts_with("Partial: sizes are lower bounds"));
        assert!(view.proposed.is_empty());
        assert_eq!(
            view.actions.iter().map(|a| a.0).collect::<Vec<_>>(),
            vec!['o', 'x']
        );
        assert_eq!(view.dismiss_label, HOST_SETTINGS_DONE_LABEL);
        assert_eq!(view.open_rows, [0]);
        let mut files = inventory;
        files.rows[0].kind = SizeRowKind::File;
        let view = host_settings_sizes(&files, &[], false, None);
        assert!(view.open_rows.is_empty());
        assert_eq!(view.actions.len(), 1);
        assert_eq!(view.actions[0].2, SizesActionKind::ToggleExclude);
        files.rows.clear();
        assert!(host_settings_sizes(&files, &[], false, None)
            .actions
            .is_empty());
    }

    #[test]
    fn limit_question_keeps_rejected_text_and_names_the_layer() {
        let current = PolicyValue {
            value: 128 << 20,
            source: PolicySource::Config(Layer::Default),
            key: "agents.hostSettings.maxBytes".into(),
        };
        let fresh = host_settings_limit(BudgetDimension::Bytes, &current, 192 << 20, true, None);
        assert_eq!(fresh.prompt.default.as_deref(), Some("128MiB"));
        assert!(fresh.prompt.body.contains("Suggested: 192MiB (provisional"));
        let again = host_settings_limit(
            BudgetDimension::Bytes,
            &current,
            192 << 20,
            false,
            Some(RejectedInput {
                text: "lots".into(),
                reason: "not a size".into(),
            }),
        );
        // Enter keeps the current value; the rejected text is quoted, not resubmitted.
        assert_eq!(again.prompt.default.as_deref(), Some("128MiB"));
        assert!(again
            .prompt
            .body
            .starts_with("lots was not accepted: not a size"));
    }

    #[test]
    fn exclusion_questions_always_warn() {
        let view = host_settings_exclusions(
            "codex",
            vec![ExclusionEntry {
                path: ".codex/x\n".into(),
                origin: PolicySource::ThisLaunch,
                proposed: true,
            }],
            None,
        );
        assert_eq!(view.warning, HOST_SETTINGS_EXCLUSION_WARNING);
        assert_eq!(view.entries[0].path, ".codex/x\u{fffd}");
        let (prompt, _) = host_settings_exclude_path(&[".codex".into()], None);
        assert!(prompt.body.contains(HOST_SETTINGS_EXCLUSION_WARNING));
        assert!(prompt.body.contains("~/.codex"));
    }

    #[test]
    fn save_questions_show_masking_and_never_save_on_dismissal() {
        let scope = host_settings_save_scope(
            "codex",
            &[HostCopyScopeOption {
                scope: HostCopySaveScope::Global,
                path: "/home/u/.awman/config.json".into(),
                masked_by: vec![(
                    "agents.hostSettings.overrides.codex.maxBytes".into(),
                    Layer::Repo,
                )],
            }],
        );
        assert_eq!(scope.keys(), vec!['g', 'b']);
        assert!(scope.choices[0].label.contains("overridden by repo"));
        assert_eq!(scope.default_on_dismiss, Some(None));
        let confirm = host_settings_save_confirm(&HostCopySavePreview {
            scope: HostCopySaveScope::Global,
            path: "/home/u/.awman/config.json".into(),
            writes: vec![(
                "agents.hostSettings.overrides.codex.exclude".into(),
                HostExcludePath::parse(".codex/cache")
                    .unwrap()
                    .as_str()
                    .into(),
            )],
            masked_by: vec![],
        });
        assert_eq!(confirm.default_on_dismiss, Some(false));
        assert!(confirm
            .body
            .contains("agents.hostSettings.overrides.codex.exclude = .codex/cache"));
    }

    /// WI 0165 UX pass: the defects found driving the real CLI and TUI.
    #[test]
    fn ux_pass_answers_read_as_they_behave() {
        // A limit that was not exceeded is suggested as kept, not raised.
        let entries = PolicyValue {
            value: 5000,
            source: PolicySource::Config(Layer::Default),
            key: "agents.hostSettings.maxEntries".into(),
        };
        let kept = host_settings_limit(BudgetDimension::Entries, &entries, 5000, false, None);
        assert!(kept
            .prompt
            .body
            .contains("Suggested: keep 5,000; this limit was not exceeded."));
        assert!(kept.prompt.body.contains("Current: 5,000"));
        assert_eq!(kept.prompt.default.as_deref(), Some("5000"));
        let capped = PolicyValue {
            value: HostCopyPolicy::MAX_ENTRIES,
            ..entries
        };
        let question =
            host_settings_limit(BudgetDimension::Entries, &capped, capped.value, true, None);
        assert!(question.prompt.body.contains("maximum is 1,000,000"));
        assert!(!question.prompt.body.contains("was not exceeded"));
        // An empty path answer goes back; it never resubmits a rejected path.
        let (path, _) = host_settings_exclude_path(
            &[".codex".into()],
            Some(RejectedInput {
                text: "/etc".into(),
                reason: "no".into(),
            }),
        );
        assert_eq!(path.default, None);
        assert!(path.body.contains("An empty answer goes back to the list."));
        // Plain reasons for typed paths.
        let absolute = HostExcludePath::parse("/etc/passwd").unwrap_err();
        assert!(exclusion_input_problem(&absolute).contains("relative to your home folder"));
        // Enter saves at the review (cli.md); Esc and `n` go back.
        let review = host_settings_save_confirm(&HostCopySavePreview {
            scope: HostCopySaveScope::Global,
            path: "/home/u/.awman/config.json".into(),
            writes: vec![(
                "agents.hostSettings.overrides.codex.maxBytes".into(),
                "256MiB".into(),
            )],
            masked_by: vec![],
        });
        assert_eq!(review.answer_for_key('\n'), Some(true));
        assert_eq!(review.answer_for_key('n'), Some(false));
        assert_eq!(review.default_on_dismiss, Some(false));
        // One entry is singular.
        assert_eq!(entries_text(1), "1 entry");
        assert_eq!(entries_text(2210), "2,210 entries");
    }

    #[test]
    fn numbers_and_limits_are_legible() {
        assert_eq!(thousands(5000), "5,000");
        assert_eq!(thousands(999), "999");
        assert_eq!(thousands(1_000_000), "1,000,000");
        assert_eq!(limit_spelling(128 << 20), "128MiB");
        assert_eq!(limit_spelling(1500), "1500 bytes");
    }
}
