//! Interactive input for linking. No flag or pipe can approve a browser.
use crate::command::error::CommandError;
use crate::data::prompt::Prompt;
use crate::frontend::cli::command_frontend::CliFrontend;
use std::io::Read;

/// Ask Layer 2's browser-link approval (`prompts::browser_link_approval`)
/// through the CLI's one keyed renderer. Only the approve key grants: a
/// dismissal, the end of input, or a run that cannot ask denies; a typo asks
/// again; Ctrl-C is `Aborted`, so no decision is sent. A stdin that is not a
/// terminal (`terminal` is false) is refused before anything is read.
pub fn confirm(
    frontend: &CliFrontend,
    prompt: &Prompt<bool>,
    terminal: bool,
) -> Result<bool, CommandError> {
    if !terminal {
        return Err(crate::command::commands::link::invalid(
            "run this command in an interactive terminal",
        ));
    }
    frontend.pick_from_prompt(prompt)
}

pub fn read_token() -> Result<String, CommandError> {
    let mut token = String::new();
    std::io::stdin()
        .read_to_string(&mut token)
        .map_err(|e| CommandError::Other(e.to_string()))?;
    Ok(token.trim().to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::command::commands::link::BrowserLinkRequest;
    use crate::frontend::cli::per_command::helpers::script::{ctrl, key, line, ScriptedKeys};
    use crate::frontend::cli::per_command::prompt_contracts::interactive_cli;
    use crossterm::event::KeyCode;

    fn approval() -> Prompt<bool> {
        crate::command::prompts::browser_link_approval(&BrowserLinkRequest {
            code: "web-ABCD-EFGH".into(),
            origin: "http://127.0.0.1:7777".into(),
            listener: "local".into(),
            listen: "127.0.0.1:7777".into(),
            transport: "loopback_http".into(),
            expires_in_secs: 125,
            reconnect: false,
        })
    }

    /// Only the approve key grants; Ctrl-C is an interrupt (no decision is
    /// sent), never a denial typed on the person's behalf; every other
    /// non-answer denies; and a stdin that is not a terminal is refused.
    #[test]
    fn only_yes_approves_and_ctrl_c_aborts() {
        let mut cli = interactive_cli();
        let prompt = approval();
        assert!(prompt.body.contains("web-ABCD-EFGH") && prompt.body.contains("2m5s"));
        let keys = ScriptedKeys::install([ctrl('c')]);
        assert!(matches!(
            confirm(&cli, &prompt, true),
            Err(CommandError::Aborted)
        ));
        assert!(keys.token().is_cancelled());
        let _keys = ScriptedKeys::install(line("y"));
        assert!(confirm(&cli, &prompt, true).unwrap());
        for typed in [
            vec![key(KeyCode::Esc)],
            line(""),
            line("n"),
            line("yes").into_iter().chain(line("n")).collect(),
            vec![],
        ] {
            let _keys = ScriptedKeys::install(typed.clone());
            assert!(!confirm(&cli, &prompt, true).unwrap(), "{typed:?}");
        }
        let _keys = ScriptedKeys::install(line("y"));
        assert!(confirm(&cli, &prompt, false).is_err(), "not a terminal");
        cli.non_interactive = true;
        assert!(!confirm(&cli, &prompt, true).unwrap(), "no flag approves");
    }
}
