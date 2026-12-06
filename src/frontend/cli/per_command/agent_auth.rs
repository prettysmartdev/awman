//! `AgentAuthFrontend` impl for the CLI.
//!
//! The CLI asks Layer 2's `prompts::agent_auth` only when stdin is a TTY;
//! otherwise it returns the CLI profile's answer from
//! `src/command/headless.rs` — which, alone among the three headless
//! profiles, declines rather than injecting a human user's host credentials
//! nobody consented to.

use crate::command::commands::agent_auth::{AgentAuthDecision, AgentAuthFrontend};
use crate::command::error::CommandError;
use crate::data::session::AgentName;

use crate::frontend::cli::command_frontend::CliFrontend;

impl AgentAuthFrontend for CliFrontend {
    fn ask_agent_auth_consent(
        &mut self,
        agent: &AgentName,
        env_var_names: &[&str],
    ) -> Result<AgentAuthDecision, CommandError> {
        if self.non_interactive {
            return Ok(self.headless.agent_auth_consent());
        }
        self.pick_from_prompt(&crate::command::prompts::agent_auth(
            agent.as_str(),
            env_var_names,
        ))
    }
}
