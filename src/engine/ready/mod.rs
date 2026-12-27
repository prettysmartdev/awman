//! `engine::ready` — `ReadyEngine`. Multi-phase state machine for `awman ready`.

use crate::data::config::resolved_builtin::ResolvedBuiltinConfig;

use crate::data::preparation::PreparationPolicy;
use crate::data::session::{AgentName, Session};
use crate::data::setup_step::ReadyStep;
use crate::data::step_status::StepStatus;
use crate::engine::agent::{audit::AuditRunFailure, AgentEngine};
use crate::engine::agent_runtime::{AgentRuntimeEngine, ImageAcquisition};
use crate::engine::error::EngineError;
use std::sync::Arc;
#[cfg(test)]
mod contracts;
pub mod frontend;
pub mod host_agent;
pub(crate) mod installed_program;
mod phases;

pub use crate::data::ready_phase::{ReadyFailure, ReadyPhase};
// Re-exported at the module root so the many call sites that name the ping
// result or the greeting table keep their import path; the host execution
// itself is reachable only through `HostAgentPinger`.
pub use crate::data::ready_summary::{ReadyImageAction, ReadySummary};
pub use crate::engine::image_prep::ImageImporter;
pub use frontend::ReadyFrontend;
pub use host_agent::{
    select_random_greeting, HostAgentPinger, HostRefreshOutcome, LocalAgentPingResult,
    ReadyHostPing, GREETINGS,
};

#[derive(Debug, Clone)]
pub struct ReadyEngineOptions {
    pub agent: AgentName,
    /// Session setup with a list of agents: exactly these, `agent` among
    /// them, are prepared and checked, and each is required. Empty: `agent`,
    /// with a look at the repository's other agents.
    pub only_agents: Vec<AgentName>,
    /// `--refresh`: refresh the templates and run the Dockerfile audit.
    /// `None` never audits (session setup, plain `ready`).
    pub refresh: Option<RefreshAudit>,
    /// How images are prepared: `Ready` with `ready`'s `--build` and
    /// `--no-cache`, or `SessionSetup` (API setup builds missing or stale
    /// source images without forcing a rebuild).
    pub image_policy: crate::engine::image_prep::BuildPolicy,
    /// `Full` keeps the host-agent ping and optional audit. `ImagesOnly`
    /// (an explicit `ready --prepare-only`) prepares images and never
    /// runs either.
    pub preparation: PreparationPolicy,
    /// The invocation's cancel (Ctrl-C, a closed tab or an API cancel
    /// request): it stops builds, imports and the audit agent.
    pub cancel: tokio_util::sync::CancellationToken,
}

/// What `ready --refresh` audits with.
#[derive(Debug, Clone)]
pub struct RefreshAudit {
    /// Launches the audit agent with the command layer's shared steps.
    pub launcher: Arc<dyn crate::engine::agent::audit::AuditLauncher>,
    /// A named project's audit scope: every bound repository mounted and the
    /// project setup writable. `None` audits the single repository.
    pub scope: Option<crate::engine::init::AuditScope>,
    /// `--allow-docker`: the audit agent may reach the host Docker daemon.
    pub allow_docker: bool,
    /// `--headless`: the audit agent runs without a terminal.
    pub non_interactive: bool,
}

pub struct ReadyEngine {
    session: Arc<Session>,
    runtime: Arc<dyn AgentRuntimeEngine>,
    agent_engine: Arc<AgentEngine>,
    options: ReadyEngineOptions,
    phase: ReadyPhase,
    summary: ReadySummary,
    /// The one handle permitted to execute an agent binary on the host
    /// (F-38). `awman ready`'s local-agent check is authorized trigger (a)
    /// in `security.md`.
    host_agent: Arc<dyn ReadyHostPing>,
    /// `options.agent` resolved once, on the first step, and read by every
    /// later phase (its host ping included) so one `ready` run never mixes
    /// two versions of a definition.
    definition: Option<crate::engine::agent::ResolvedAgent>,
    preparer: crate::engine::image_prep::AgentImagePreparer,
    /// The agents this run's image pass settled (prepared, failed or
    /// untrusted). Their rows and failures are the pass's; the other-agent
    /// check does not decide or report them again.
    settled: Vec<String>,
    /// Why the selected agent's image is not ready (its base, its own
    /// preparation or its CLI), from the last image pass: the typed launch
    /// failure an audit reports instead of starting.
    image_error: Option<Arc<EngineError>>,
}

impl ReadyEngine {
    /// The builtin settings a `ReadyEngine` for `runtime` needs: resolved and
    /// validated for a runtime that imports images, `None` for one that builds
    /// them (Docker, Apple Containers). A `builtin` block is never read, so an
    /// invalid or widening one cannot fail `ready` on a runtime that ignores it.
    pub fn builtin_inputs(
        session: &Session,
        runtime: &dyn AgentRuntimeEngine,
    ) -> Result<Option<ResolvedBuiltinConfig>, crate::data::error::DataError> {
        if runtime.capabilities().image_acquisition == ImageAcquisition::Import {
            session.effective_config().builtin_settings().map(Some)
        } else {
            Ok(None)
        }
    }

    /// `resolved` comes from [`ReadyEngine::builtin_inputs`].
    pub fn new(
        resolved: Option<ResolvedBuiltinConfig>,
        data_home: std::path::PathBuf,
        session: Arc<Session>,
        runtime: Arc<dyn AgentRuntimeEngine>,
        agent_engine: Arc<AgentEngine>,
        options: ReadyEngineOptions,
    ) -> Self {
        let runtime_name = runtime.runtime_name().to_string();
        let imports = runtime.capabilities().image_acquisition == ImageAcquisition::Import;
        debug_assert!(
            imports == resolved.is_some(),
            "builtin inputs must come from ReadyEngine::builtin_inputs"
        );
        let builder_enabled = resolved.as_ref().is_some_and(|r| r.builder_enabled);
        let context = crate::engine::image_prep::ImageBuildContext::for_session(
            &session,
            options.agent.as_str(),
        );
        let preparer = match resolved {
            Some(resolved) => crate::engine::image_prep::AgentImagePreparer::new(
                resolved,
                runtime.clone(),
                data_home,
                context,
            ),
            None => crate::engine::image_prep::AgentImagePreparer::for_building_runtime(
                runtime.clone(),
                data_home,
                context,
            ),
        }
        .with_setup_root(crate::engine::image_prep::image_setup_root(&session))
        .with_definition_env(session.env().clone())
        .with_default_source_agent(session.configured_agent().as_str())
        .with_cancel(&options.cancel);
        let mut summary = ReadySummary::new(runtime_name);
        summary.preparation_policy = options.preparation;
        summary.image_action =
            match runtime.capabilities().image_acquisition == ImageAcquisition::Import {
                true if builder_enabled => ReadyImageAction::BuildAndImport,
                true => ReadyImageAction::Import,
                false => ReadyImageAction::Build,
            };
        // The ping must never run inside any bound checkout or the project
        // setup folder, so every pinned binding root is excluded as well.
        let host_agent = HostAgentPinger::with_env(session.env().clone())
            .with_checkout_roots(host_agent::ping_excluded_roots(&session, None));
        Self {
            session,
            runtime: runtime.clone(),
            agent_engine,
            options,
            phase: ReadyPhase::Preflight,
            summary,
            host_agent: Arc::new(host_agent),
            definition: None,
            preparer,
            settled: Vec::new(),
            image_error: None,
        }
    }

    #[cfg(test)]
    pub(crate) fn set_host_ping(&mut self, ping: Arc<dyn ReadyHostPing>) {
        self.host_agent = ping;
    }
}
