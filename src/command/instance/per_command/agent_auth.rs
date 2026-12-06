//! `AgentAuthFrontend` impl for the instance host (TUI, web and relayed CLI).

use crate::command::commands::agent_auth::{AgentAuthDecision, AgentAuthFrontend};
use crate::command::error::CommandError;
use crate::command::instance::frontend::InstanceCommandFrontend;
use crate::data::dialog::{AgentAuthState, DialogRequest, DialogResponse};
use crate::data::session::AgentName;

impl AgentAuthFrontend for InstanceCommandFrontend {
    fn ask_agent_auth_consent(
        &mut self,
        agent: &AgentName,
        env_var_names: &[&str],
    ) -> Result<AgentAuthDecision, CommandError> {
        if let Some(defaults) = self.cli_defaults() {
            return Ok(defaults.agent_auth_consent());
        }
        let prompt = crate::command::prompts::agent_auth(agent.as_str(), env_var_names);
        let dismissed = prompt
            .default_on_dismiss
            .unwrap_or(AgentAuthDecision::DeclineOnce);
        let response = self.ask_dialog(DialogRequest::AgentAuth(AgentAuthState {
            agent_name: agent.as_str().to_string(),
            env_vars: env_var_names.iter().map(|s| s.to_string()).collect(),
            prompt,
        }))?;
        Ok(match response {
            DialogResponse::AgentAuth(decision) => decision,
            _ => dismissed,
        })
    }
}

#[cfg(test)]
mod tests {
    use crate::command::commands::agent_auth::{AgentAuthDecision, AgentAuthFrontend};
    use crate::command::commands::mount_scope::{MountScopeDecision, MountScopeFrontend};
    use crate::command::instance::feeds::TabCommandFeeds;
    use crate::command::instance::frontend::{DialogChannels, InstanceCommandFrontend};
    use crate::data::dialog::{DialogRequest, DialogResponse};
    use crate::data::session::AgentName;

    /// A relayed CLI's instance frontend: the user answers on the CLI's
    /// terminal, so no headless default applies.
    fn relayed_cli() -> (
        InstanceCommandFrontend,
        std::sync::mpsc::Receiver<DialogRequest>,
        std::sync::mpsc::Sender<DialogResponse>,
    ) {
        let (request_tx, requests) = std::sync::mpsc::channel();
        let (responses, response_rx) = std::sync::mpsc::channel();
        let (stdout, _) = tokio::sync::mpsc::unbounded_channel();
        let (stdin_tx, stdin_rx) = tokio::sync::mpsc::unbounded_channel();
        let frontend = InstanceCommandFrontend::new(
            crate::command::dispatch::parsed_input::parse(
                "ready",
                crate::command::dispatch::catalogue::CommandCatalogue::get(),
            )
            .unwrap(),
            DialogChannels::new(request_tx, response_rx),
            crate::engine::agent_runtime::AgentIo {
                stdout: stdout.clone(),
                stderr: stdout,
                stdin_tx,
                stdin_rx,
                resize: None,
                initial_size: None,
            },
            TabCommandFeeds::new(),
        )
        .with_kind(crate::command::dispatch::catalogue::FrontendKind::Relayed {
            origin: crate::command::dispatch::catalogue::RelayOrigin::Cli,
        });
        (frontend, requests, responses)
    }

    /// Every answer the relayed CLI sends for the credentials question —
    /// the prompt's own decision, across the wire — is one the host accepts,
    /// and Layer 2 decodes it to that decision. Esc is decline-once.
    #[test]
    fn a_relayed_cli_agent_auth_answer_is_accepted_and_decodes() {
        let agent = AgentName::new("claude").unwrap();
        for (answer, expected) in [
            (
                DialogResponse::AgentAuth(AgentAuthDecision::Accept),
                AgentAuthDecision::Accept,
            ),
            (
                DialogResponse::AgentAuth(AgentAuthDecision::Decline),
                AgentAuthDecision::Decline,
            ),
            (
                DialogResponse::AgentAuth(AgentAuthDecision::DeclineOnce),
                AgentAuthDecision::DeclineOnce,
            ),
            (DialogResponse::Dismissed, AgentAuthDecision::DeclineOnce),
        ] {
            let (mut frontend, requests, responses) = relayed_cli();
            let wire: DialogResponse =
                serde_json::from_slice(&serde_json::to_vec(&answer).unwrap()).unwrap();
            responses.send(wire.clone()).unwrap();
            let decision = frontend
                .ask_agent_auth_consent(&agent, &["ANTHROPIC_API_KEY"])
                .unwrap();
            assert_eq!(decision, expected);
            let request = requests.try_recv().unwrap();
            let DialogRequest::AgentAuth(state) = &request else {
                panic!("expected the credentials question, got {request:?}");
            };
            assert!(request.accepts(&wire), "{wire:?}");
            assert_eq!(state.prompt.choices.len(), 3);
        }
        // A key or a yes/no is not an answer to it.
        let request = DialogRequest::AgentAuth(crate::data::dialog::AgentAuthState {
            agent_name: "claude".into(),
            env_vars: vec![],
            prompt: crate::command::prompts::agent_auth("claude", &[]),
        });
        for wrong in [DialogResponse::Char('y'), DialogResponse::Yes] {
            assert!(!request.accepts(&wrong), "{wrong:?}");
        }
    }

    #[test]
    fn a_relayed_cli_mount_scope_answer_is_accepted_and_decodes() {
        for (answer, expected) in [
            (
                DialogResponse::MountScope(MountScopeDecision::MountGitRoot),
                MountScopeDecision::MountGitRoot,
            ),
            (
                DialogResponse::MountScope(MountScopeDecision::MountCurrentDirOnly),
                MountScopeDecision::MountCurrentDirOnly,
            ),
            (
                DialogResponse::MountScope(MountScopeDecision::Abort),
                MountScopeDecision::Abort,
            ),
            (DialogResponse::Dismissed, MountScopeDecision::Abort),
        ] {
            let (mut frontend, requests, responses) = relayed_cli();
            let wire: DialogResponse =
                serde_json::from_slice(&serde_json::to_vec(&answer).unwrap()).unwrap();
            responses.send(wire.clone()).unwrap();
            let decision = frontend
                .ask_mount_scope(std::path::Path::new("/r"), std::path::Path::new("/r/web"))
                .unwrap();
            assert_eq!(decision, expected);
            let request = requests.try_recv().unwrap();
            assert!(request.accepts(&wire), "{wire:?}");
            assert!(!request.accepts(&DialogResponse::Char('r')));
        }
    }
}
