//! Local and relayed CLI presentation of command-owned recovery stages.
use super::{helpers, relay};
use crate::command::{error::CommandError, launch::LaunchReports};
use crate::data::{
    dialog::{DialogRequest, ReviewRequest},
    host_settings_recovery::*,
    prompt::Prompt,
};
use crate::frontend::{cli::CliFrontend, host_settings as text};

impl LaunchReports for CliFrontend {
    fn ask_host_settings_recovery(
        &mut self,
        stage: &HostSettingsRecoveryPrompt,
    ) -> Result<HostSettingsRecoveryAnswer, CommandError> {
        use HostSettingsRecoveryAnswer as A;
        use HostSettingsRecoveryPrompt as S;
        if self.non_interactive || self.is_json_mode() {
            return Ok(A::Unavailable);
        }
        Ok(match stage {
            S::Measuring { review, running } => {
                progress(review, || running.has_changed().is_err())?;
                A::StopMeasuring
            }
            S::Overview(overview) => {
                let mut prompt = overview.prompt.clone();
                prompt.body = crate::command::prompts::host_settings_overview_text(overview);
                A::Overview(pick(self, &prompt)?)
            }
            S::Sizes(view) => A::Sizes(sizes(view)?),
            S::Limit(question) => A::Limit(self.ask_text_prompt(&question.prompt)?),
            S::Exclusions(view) => A::Exclusions(exclusions(view)?),
            S::ExcludePath(prompt, _) => A::ExcludePath(self.ask_text_prompt(prompt)?),
            S::SaveScope(prompt) => A::SaveScope(pick(self, prompt)?),
            S::SaveConfirm(prompt) => {
                let request = DialogRequest::Review(
                    crate::command::prompts::host_settings_save_review(prompt),
                );
                let response = relay::render_dialog(
                    self,
                    request,
                    &tokio_util::sync::CancellationToken::new(),
                );
                A::SaveConfirm(crate::command::prompts::host_settings_save_answer(
                    prompt, response,
                )?)
            }
        })
    }
}

pub(crate) fn progress(
    review: &ReviewRequest,
    finished: impl Fn() -> bool,
) -> Result<(), CommandError> {
    use crate::frontend::render_helpers::terminal_safe_line;
    eprintln!(
        "{}  [Esc] {}  [Ctrl-C] interrupt",
        terminal_safe_line(&review.title),
        terminal_safe_line(&review.dismiss_label)
    );
    helpers::wait_for_progress(finished)
}

fn pick<D: Clone + PartialEq>(cli: &CliFrontend, prompt: &Prompt<D>) -> Result<D, CommandError> {
    let safe = relay::safe_prompt(prompt);
    let answer = cli.pick_from_prompt(&safe)?;
    if let Some(choice) = safe.choices.iter().find(|choice| choice.value == answer) {
        eprintln!("awman: {}…", choice.label);
    }
    Ok(answer)
}

fn show(title: &str, heading: &str, rows: Vec<String>) {
    use crate::frontend::render_helpers::{terminal_safe_line, terminal_safe_text};
    eprintln!(
        "awman: {}\n{}",
        terminal_safe_line(title),
        terminal_safe_text(heading)
    );
    for (i, row) in rows.iter().enumerate() {
        eprintln!("  [{}] {row}", i + 1);
    }
}

/// Only parse the displayed key and row; the command owns all exclusion validation.
pub(crate) fn sizes(view: &SizesView) -> Result<SizesAction, CommandError> {
    show(&view.title, &view.heading, text::sizes_rows(view));
    for line in text::sizes_tail(view) {
        eprintln!("  {line}");
    }
    eprintln!(
        "{}",
        crate::command::prompts::HOST_SETTINGS_EXCLUSION_WARNING
    );
    // The example names a row the action accepts (a folder for open).
    let first_folder = view.open_rows.first().copied();
    for (key, label, kind) in &view.actions {
        let example = match kind {
            SizesActionKind::Open => first_folder,
            SizesActionKind::ToggleExclude => (!view.inventory.rows.is_empty()).then_some(0),
            _ => {
                eprintln!("  [{key}] {label}");
                continue;
            }
        };
        // An action with no eligible row (no folder to open) is not listed.
        if let Some(i) = example {
            eprintln!("  [{key}N] {label} (e.g. {key}{})", i + 1);
        }
    }
    eprintln!("  [Enter/Esc] {}   [Ctrl-C] interrupt", view.dismiss_label);
    loop {
        let Some(line) = helpers::read_line("choice:")? else {
            return Ok(SizesAction::Done);
        };
        if line.is_empty() {
            return Ok(SizesAction::Done);
        }
        let mut chars = line.chars();
        let key = chars.next().unwrap_or_default();
        let index = chars
            .as_str()
            .trim()
            .parse::<usize>()
            .ok()
            .and_then(|n| n.checked_sub(1));
        for (offered, _, kind) in &view.actions {
            if key != *offered {
                continue;
            }
            match kind {
                SizesActionKind::Open => {
                    if let Some(i) = index.filter(|i| view.open_rows.contains(i)) {
                        return Ok(SizesAction::Open(i));
                    }
                }
                SizesActionKind::ToggleExclude => {
                    if let Some(i) = index.filter(|i| *i < view.inventory.rows.len()) {
                        return Ok(SizesAction::ToggleExclude(i));
                    }
                }
                SizesActionKind::Up if view.can_go_up && chars.as_str().is_empty() => {
                    return Ok(SizesAction::Up)
                }
                SizesActionKind::Done if chars.as_str().is_empty() => return Ok(SizesAction::Done),
                _ => {}
            }
        }
        eprintln!("awman: choose a displayed action and row number; only folders can be opened.");
    }
}

pub(crate) fn exclusions(view: &ExclusionsView) -> Result<ExclusionsAction, CommandError> {
    show(&view.title, "", text::exclusion_rows(view));
    if view.entries.is_empty() {
        eprintln!("  (none)");
    }
    eprintln!("{}", text::remaining(view));
    eprintln!(
        "{}",
        crate::frontend::render_helpers::terminal_safe_text(&view.warning)
    );
    for (key, label, kind) in &view.actions {
        eprintln!(
            "  [{key}{}] {label}",
            if *kind == ExclusionsActionKind::Remove {
                "N"
            } else {
                ""
            }
        );
    }
    eprintln!("  [Enter/Esc] {}   [Ctrl-C] interrupt", view.dismiss_label);
    loop {
        let Some(line) = helpers::read_line("choice:")? else {
            return Ok(ExclusionsAction::Done);
        };
        if line.is_empty() {
            return Ok(ExclusionsAction::Done);
        }
        let mut chars = line.chars();
        let key = chars.next().unwrap_or_default();
        for (offered, _, kind) in &view.actions {
            if key != *offered {
                continue;
            }
            match kind {
                ExclusionsActionKind::Add if chars.as_str().is_empty() => {
                    return Ok(ExclusionsAction::Add)
                }
                ExclusionsActionKind::Remove => {
                    if let Some(i) = chars
                        .as_str()
                        .trim()
                        .parse::<usize>()
                        .ok()
                        .and_then(|n| n.checked_sub(1))
                        .filter(|i| *i < view.entries.len())
                    {
                        return Ok(ExclusionsAction::Remove(i));
                    }
                }
                ExclusionsActionKind::Done if chars.as_str().is_empty() => {
                    return Ok(ExclusionsAction::Done)
                }
                _ => {}
            }
        }
        eprintln!("awman: choose a displayed action; removing an entry needs its row number.");
    }
}

#[cfg(test)]
mod contracts {
    use super::*;
    use crate::frontend::{
        cli::per_command::{
            helpers::script::{line, ScriptedKeys},
            prompt_contracts::interactive_cli,
        },
        host_settings::fixtures,
    };

    #[test]
    fn table_typos_never_apply_an_action_or_pick_an_unlisted_row() {
        let mut cli = interactive_cli();
        let keys = ScriptedKeys::install(
            line("x0")
                .into_iter()
                .chain(line("x99"))
                .chain(line("o2"))
                .chain(line("x2")),
        );
        assert_eq!(
            cli.ask_host_settings_recovery(&HostSettingsRecoveryPrompt::Sizes(fixtures::sizes()))
                .unwrap(),
            HostSettingsRecoveryAnswer::Sizes(SizesAction::ToggleExclude(1))
        );
        drop(keys);
        let keys =
            ScriptedKeys::install(line("d0").into_iter().chain(line("d99")).chain(line("d1")));
        assert_eq!(
            cli.ask_host_settings_recovery(&HostSettingsRecoveryPrompt::Exclusions(
                fixtures::exclusions()
            ))
            .unwrap(),
            HostSettingsRecoveryAnswer::Exclusions(ExclusionsAction::Remove(0))
        );
        drop(keys);
        let _keys = ScriptedKeys::install(line(""));
        assert_eq!(
            cli.ask_host_settings_recovery(&HostSettingsRecoveryPrompt::Sizes(fixtures::sizes()))
                .unwrap(),
            HostSettingsRecoveryAnswer::Sizes(SizesAction::Done)
        );
    }

    #[test]
    fn displayed_paths_are_complete_escaped_and_partial_rows_are_lower_bounds() {
        let v = fixtures::sizes();
        let rows = text::sizes_rows(&v);
        assert!(rows[0].contains("at least 7.8 KiB"));
        assert!(rows[0].contains("1,234 entries"));
        assert!(!rows[1].contains("at least"));
        assert!(v.heading.contains("Partial: sizes are lower bounds"));
        let files = text::sizes_tail(&v).join("\n");
        assert!(files.contains(&"long-".repeat(30)));
        assert!(files.contains("\\n\\u{1b}[2J"));
        assert!(!files.contains('\u{1b}'));
        assert!(text::remaining(&fixtures::exclusions()).contains("40 B"));
        assert!(text::exclusion_rows(&fixtures::exclusions())[0].contains("this_launch"));
    }
}
