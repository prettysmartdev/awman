//! Checks and resolutions a workflow run makes before the engine exists.
//!
//! Decision Q13 (WI 0114 F-51): the helpers `squad/evaluation.rs` imports live
//! here rather than inside `exec_workflow`, so the squad evaluator does not
//! reach into the command it is a sibling of. Every one of them answers a
//! question about a *workflow*, not about this invocation of `exec workflow`:
//! which agents it will launch, whether their images exist, whether its flag
//! combination is coherent, and how to render the answer when it is not.

/// Where an image build's raw output stream goes when it is not wanted in the
/// caller's message sink. The squad daemon implements this with a per-build
/// log file so build output never floods the daemon log; `begin`/`finish` are
/// its hooks for the lifecycle messages (including the log file's path) that
/// replace the streamed lines.
use std::collections::HashMap;

use crate::command::commands::exec_workflow::{parse_leader_flag, ExecWorkflowCommandFlags};
use crate::command::commands::launch_policy::LaunchPolicy;
use crate::command::dispatch::Engines;
use crate::command::error::CommandError;
use crate::data::config::{DynamicWorkflowsSource, ResolvedDynamicWorkflows};
use crate::data::message::{MessageLevel, UserMessage, UserMessageSink};
use crate::data::session::Session;
use crate::data::workflow_definition::Workflow;
use crate::engine::error::EngineError;
#[cfg(test)]
#[path = "workflow_preflight_contracts.rs"]
mod image_contracts;

/// Review and approve, once per distinct agent, every custom definition the
/// workflow's steps will launch — before any of them is resolved, so a
/// workflow never fails halfway on an unapproved definition.
///
/// Agents resolve with the ACP preflight's precedence: step → workflow →
/// effective default (`--agent`, then config). A step that resolves to no
/// agent is left for the preflight below to report.
pub(crate) fn ensure_workflow_agents_approved(
    workflow: &Workflow,
    session: &Session,
    flags: &ExecWorkflowCommandFlags,
    frontend: &mut dyn crate::command::commands::agent_trust::AgentTrustFrontend,
) -> Result<(), CommandError> {
    let plan =
        crate::command::commands::workflow_prerequisites::WorkflowPreflightPlan::for_workflow(
            workflow, session, flags,
        )?;
    let agents = plan
        .needs
        .needs
        .iter()
        .filter_map(|need| match &need.prerequisite {
            crate::data::workflow_prerequisites::WorkflowPrerequisite::AgentImage {
                agent, ..
            } => Some(crate::data::session::AgentName::new(agent)),
            _ => None,
        })
        .collect::<Result<Vec<_>, _>>()?;
    crate::command::commands::agent_trust::ensure_workflow_agents_trusted(
        session, &agents, frontend,
    )
}

const WORKFLOW_ACP_UNSUPPORTED: &str =
    "ACP launch mode is not yet supported for workflow steps; run the agent over ACP \
     with `awman chat` or `awman exec prompt`, or set launchMode: stdio for workflows";

/// Every workflow step's launch mode. Workflow steps run over stdio: the
/// workflow engine owns each step's execution, which ACP's JSON-RPC driver
/// would need to own instead. A step whose agent would launch over ACP
/// refuses the whole workflow before any container starts; an agent without
/// ACP support follows `agents.acpFallback` as `chat` does.
pub(crate) fn validate_workflow_acp_preflight(
    workflow: &Workflow,
    session: &Session,
    flags: &ExecWorkflowCommandFlags,
    sink: &mut dyn UserMessageSink,
) -> Result<HashMap<String, crate::data::config::agents::LaunchMode>, EngineError> {
    use crate::data::config::agents::AcpFallback;
    use crate::data::config::agents::LaunchMode;

    let config = crate::command::commands::exec_workflow::workflow_effective_config(session, flags)
        .map_err(EngineError::Data)?;
    let requested = config.launch_mode();
    let effective_default_agent = config.agent();
    let mut modes = HashMap::with_capacity(workflow.steps.len());
    for step in &workflow.steps {
        let agent_name = step
            .agent
            .as_deref()
            .or(workflow.agent.as_deref())
            .or(effective_default_agent.as_deref())
            .ok_or_else(|| {
                EngineError::Other(format!(
                    "workflow step '{}' resolves to no agent",
                    step.name
                ))
            })?;
        let agent = crate::data::session::AgentName::new(agent_name).map_err(EngineError::Data)?;
        let definition = crate::engine::agent::AgentRegistry::resolve_for_session(session, &agent)?;
        let mode = if requested == LaunchMode::Acp && !definition.supports_acp {
            if config.acp_fallback() == AcpFallback::Error {
                return Err(EngineError::Other(format!(
                    "workflow ACP pre-flight failed: step '{}' uses agent '{}', which does not support ACP",
                    step.name,
                    agent.as_str()
                )));
            }
            sink.write_message(UserMessage {
                level: MessageLevel::Warning,
                text: format!(
                    "workflow step '{}': agent '{}' does not support ACP; falling back to stdio for this session — see agents.acpFallback",
                    step.name,
                    agent.as_str()
                ),
            });
            LaunchMode::Stdio
        } else {
            requested
        };
        modes.insert(step.name.clone(), mode);
    }

    // Workflow steps cannot yet be driven over ACP. Unlike direct `chat` /
    // `exec prompt`, the workflow `AgentExecutionFactory` owns and returns the
    // `AgentExecution` that an `AcpSession` also needs to own to run the
    // JSON-RPC driver (initialize → session/new → session/prompt). Until that
    // ownership contract is reworked, a workflow ACP step would launch a
    // container we never speak ACP to — the agent blocks awaiting `initialize`
    // while awman holds stdin open — and the step would report a false success.
    // Fail closed, before any container starts, rather than ship that hang.
    // Unsupported-agent steps that fell back to `stdio` above still run.
    if modes.values().any(|m| matches!(m, LaunchMode::Acp)) {
        return Err(EngineError::NotImplemented(WORKFLOW_ACP_UNSUPPORTED));
    }
    Ok(modes)
}

/// An explicit `--yolo` reaches every step, so a step whose agent has no
/// equivalent refuses the workflow before any container starts. (A default
/// yolo is applied where it can be, with a launch warning where not.)
pub(crate) fn validate_workflow_modes(
    workflow: &Workflow,
    session: &Session,
    flags: &ExecWorkflowCommandFlags,
) -> Result<(), CommandError> {
    if !flags.yolo_authorized || flags.plan {
        return Ok(());
    }
    let config =
        crate::command::commands::exec_workflow::workflow_effective_config(session, flags)?;
    let default_agent = flags.agent.clone().or_else(|| config.agent());
    for step in &workflow.steps {
        let Some(name) = step
            .agent
            .as_deref()
            .or(workflow.agent.as_deref())
            .or(default_agent.as_deref())
        else {
            continue;
        };
        let agent = crate::data::session::AgentName::new(name)?;
        let def = crate::engine::agent::AgentRegistry::resolve_for_session(session, &agent)?;
        if let Some(reason) = def.mode_gap("yolo") {
            return Err(CommandError::Other(format!(
                "exec workflow: step '{}': {reason}",
                step.name
            )));
        }
    }
    Ok(())
}

/// The dynamic-mode ACP check, before the leader runs: the generated steps
/// can only use the offered agents, so if any of them would launch over ACP
/// the run is refused before the worktree, images or leader exist.
/// [`validate_workflow_acp_preflight`] still checks the generated workflow.
pub(crate) fn validate_dynamic_acp_preflight(
    agents: &[String],
    session: &Session,
    flags: &ExecWorkflowCommandFlags,
) -> Result<(), EngineError> {
    use crate::data::config::agents::LaunchMode;

    let config = crate::command::commands::exec_workflow::workflow_effective_config(session, flags)
        .map_err(EngineError::Data)?;
    if config.launch_mode() != LaunchMode::Acp {
        return Ok(());
    }
    for name in agents {
        let agent = crate::data::session::AgentName::new(name).map_err(EngineError::Data)?;
        if crate::engine::agent::AgentRegistry::resolve_for_session(session, &agent)?.supports_acp {
            return Err(EngineError::NotImplemented(WORKFLOW_ACP_UNSUPPORTED));
        }
    }
    Ok(())
}

/// One runtime-capability check for a whole workflow, before discovery,
/// worktrees, images, prerequisites or any step (design.md "Agent launch
/// pipeline"). A runtime that cannot host a part of the run refuses the run,
/// instead of failing after earlier steps already changed the checkout.
pub(crate) fn validate_workflow_runtime(
    workflow: Option<&Workflow>,
    session: &Session,
    flags: &ExecWorkflowCommandFlags,
    runtime: &dyn crate::engine::agent_runtime::AgentRuntimeEngine,
) -> Result<(), crate::command::error::CommandError> {
    use crate::command::error::CommandError;
    let caps = runtime.capabilities();
    let name = runtime.display_name();
    if session.project_membership().is_some() && !caps.project_workspace() {
        return Err(CommandError::ProjectRuntimeUnsupported {
            runtime: name.into(),
        });
    }
    if workflow.is_some_and(|w| !w.setup.is_empty() || !w.teardown.is_empty())
        && caps.kit_declarative
    {
        return Err(CommandError::Other(format!(
            "exec workflow: the {name} runtime cannot run workflow setup or teardown containers"
        )));
    }
    if flags.worktree && session.project_membership().is_none() && !caps.arbitrary_host_mounts {
        return Err(CommandError::Other(format!(
            "exec workflow: the {name} runtime cannot mount a linked worktree's Git directory"
        )));
    }
    Ok(())
}

/// Validate the `--dynamic` / `--leader` flag relationships before any IO.
/// Runs for every `exec workflow` invocation (dynamic or not). The non-dynamic
/// missing-`workflow`-path error is handled separately in the dispatcher so the
/// existing missing-required-argument message is preserved.
pub(crate) fn validate_dynamic_flags(
    flags: &ExecWorkflowCommandFlags,
    has_inline_work_item: bool,
) -> Result<(), CommandError> {
    if flags.dynamic && flags.workflow.is_some() {
        return Err(CommandError::Other(
            "cannot specify a workflow file path with --dynamic; the path is \
             created automatically"
                .into(),
        ));
    }
    if flags.leader.is_some() && !flags.dynamic {
        return Err(CommandError::Other(
            "--leader is only valid with --dynamic".into(),
        ));
    }
    // A pushed inline work item (API `work_item`) stands in for `--work-item`.
    if flags.dynamic && flags.work_item.is_none() && !has_inline_work_item {
        return Err(CommandError::Other("--dynamic requires --work-item".into()));
    }
    if flags.dynamic && flags.plan {
        return Err(CommandError::Other(
            "--dynamic cannot be used with --plan because dynamic mode enforces --yolo".into(),
        ));
    }
    // Parse --leader eagerly so a malformed value fails before any container work.
    if let Some(raw) = &flags.leader {
        parse_leader_flag(raw)?;
    }
    Ok(())
}

/// Apply the implied flags for `--dynamic` mode (WI-0092 §4): forces `yolo`
/// and `worktree` to `true` and appends `context(workflow)` to the overlay
/// list if it is not already present. Called once before any downstream
/// resolution so all subsequent code sees the correct values.
///
/// The implied yolo is not an authorization: strict-mode agents still need
/// an explicit `--yolo` (docs/03 "strict modes").
pub(crate) fn apply_dynamic_implied_flags(flags: &mut ExecWorkflowCommandFlags) {
    flags.yolo = true;
    flags.worktree = true;
    if !flags
        .overlay
        .iter()
        .any(|o| o.trim_start().starts_with("context(workflow"))
    {
        flags.overlay.push("context(workflow)".to_string());
    }
}

/// The one way a dynamic run reads its settings (WI 0150 §2): an
/// `EffectiveConfig` built from the INVOKING session's env/repo/global config
/// and the workflow flags (so `--leader` is the `Flag` source), as
/// `factory.rs::workflow_agent_flags` does. `session` is the invoking checkout,
/// never a workflow worktree.
pub(crate) fn resolve_dynamic_workflows(
    session: &Session,
    flags: &ExecWorkflowCommandFlags,
) -> Result<ResolvedDynamicWorkflows, CommandError> {
    crate::command::commands::exec_workflow::workflow_effective_config(session, flags)?
        .dynamic_workflows()
        .map_err(CommandError::from)
}

/// Resolve the leader agent name and optional model override (WI-0092 §7,
/// WI-0095 §5, WI 0150 §2).
///
/// Precedence:
/// 1. `--leader agent::model` provided → `leader_agent = spec.agent`, `leader_model = spec.model`;
///    `--model` is ignored for the leader.
/// 2. `workflows.dynamic.defaultLeader` (repo, legacy repo key, then global)
///    and no `--leader` → it governs both the leader agent and leader model;
///    `--model` does not override the configured leader model.
/// 3. `--model` provided, no `--leader`/`defaultLeader` → default agent, `leader_model = flags.model`.
/// 4. None of the above → default agent, `leader_model = None`.
pub(crate) fn resolve_leader_model(
    flags: &ExecWorkflowCommandFlags,
    session: &Session,
    resolved: &ResolvedDynamicWorkflows,
) -> Result<(crate::data::session::AgentName, Option<String>), CommandError> {
    // 1. `--leader` flag wins. (Also reflected as the `Flag` source in
    //    `resolved`; parsed here so a malformed flag names the flag.)
    if let Some(raw) = &flags.leader {
        let spec = parse_leader_flag(raw)?;
        let agent =
            crate::data::session::AgentName::new(&spec.agent).map_err(CommandError::from)?;
        return Ok((agent, Some(spec.model)));
    }
    // 2. The configured default leader. Already validated at config load;
    //    re-parsed here to construct the leader selection. Errors name the key
    //    and file the user wrote.
    if let Some(leader) = &resolved.default_leader {
        let label = leader.source.describe("defaultLeader");
        let spec = parse_leader_flag(&leader.value)
            .map_err(|e| CommandError::Other(format!("{label}: {e}")))?;
        let agent = crate::data::session::AgentName::new(&spec.agent)
            .map_err(|e| CommandError::Other(format!("{label}: {e}")))?;
        return Ok((agent, Some(spec.model)));
    }
    // 3 & 4. `--model` + default-agent fallback (WI-0092 behavior).
    let agent = LaunchPolicy::for_session(session).resolve_agent(&flags.agent)?;
    Ok((agent, flags.model.clone()))
}

/// Name the configured leader's key and file on a leader-availability error
/// (an unknown agent, a missing Dockerfile, a failed image build), so a user
/// whose global `defaultLeader` names an agent this repo lacks sees where it
/// came from. A `--leader` (or no configured leader) leaves the error as is.
pub(crate) fn attribute_leader_error(
    resolved: &ResolvedDynamicWorkflows,
    error: CommandError,
) -> CommandError {
    match &resolved.default_leader {
        Some(leader) if leader.source != DynamicWorkflowsSource::Flag && error.exit_code() == 1 => {
            CommandError::Other(format!(
                "{error}\nThe leader is set by {}; pass --leader agent::model to override it.",
                leader.source.describe("defaultLeader")
            ))
        }
        _ => error,
    }
}

/// Validate the `workflow.toml` produced by the leader agent: checks file
/// presence, TOML parse, and agent-definition resolution. Returns the
/// parsed [`Workflow`] on success or a human-readable error string that is
/// passed to the repair loop (WI-0092 §9). Missing project Dockerfiles are
/// setup failures, checked outside the repair loop: a leader cannot fix them.
/// Where a workflow's Dockerfiles and image identity come from: the pinned
/// setup root in a named project (the primary repository or the project
/// folder, never a sibling repo), otherwise the session's Git root.
pub(crate) fn workflow_setup_root(session: &Session) -> std::path::PathBuf {
    match session.project() {
        Some(pin) => pin.setup_root.path().to_path_buf(),
        None => session.git_root().to_path_buf(),
    }
}

/// What decides whether two concurrent steps would share a settings profile:
/// the agent and profile a step without its own uses, and the concurrency.
pub(crate) struct ProfileScope {
    default_agent: Option<String>,
    profile: Option<crate::data::settings_profile::SettingsProfileName>,
    max_concurrent: Option<usize>,
}

impl ProfileScope {
    /// The scope of one run: the invoking session's config with the workflow
    /// flags applied (when the caller has them), and the command's profile.
    pub(crate) fn for_run(
        session: &Session,
        flags: Option<&ExecWorkflowCommandFlags>,
        profile: Option<&crate::data::settings_profile::SettingsProfileName>,
    ) -> Result<Self, CommandError> {
        let config = match flags {
            Some(flags) => {
                crate::command::commands::exec_workflow::workflow_effective_config(session, flags)?
            }
            None => session.effective_config(),
        };
        Ok(Self {
            default_agent: flags
                .and_then(|f| f.agent.clone())
                .or_else(|| config.agent()),
            profile: profile.cloned(),
            max_concurrent: config.max_concurrent_steps(),
        })
    }

    /// Refuse steps that may run at once with the same agent and profile.
    pub(crate) fn check(&self, workflow: &Workflow) -> Result<(), String> {
        workflow
            .validate_concurrent_profiles(
                self.default_agent.as_deref(),
                self.profile.as_ref(),
                self.max_concurrent,
            )
            .map_err(|e| e.to_string())
    }
}

pub(crate) fn validate_generated_workflow(
    generated_path: &std::path::Path,
    session: &Session,
    paths: &crate::data::RepoDockerfilePaths,
    profiles: &ProfileScope,
) -> Result<Workflow, String> {
    if !generated_path.exists() {
        return Err(format!(
            "leader agent did not produce workflow.toml at {}",
            generated_path.display()
        ));
    }
    match Workflow::load(generated_path) {
        Err(e) => Err(e.to_string()),
        Ok(wf) => {
            // Named projects: a generated step may only select a bound
            // repository (and never one in a Default session); the leader
            // gets this error back to repair.
            let slugs = session.project().map(|pin| {
                (
                    pin.bindings
                        .iter()
                        .map(|b| b.slug.to_string())
                        .collect::<Vec<_>>(),
                    pin.primary_binding().slug.to_string(),
                )
            });
            wf.validate_repo_selectors(
                slugs.as_ref().map(|(s, _)| s.as_slice()),
                slugs.as_ref().map(|(_, p)| p.as_str()),
            )
            .map_err(|e| e.to_string())?;
            profiles.check(&wf)?;
            let agents = resolve_workflow_agents(&wf, session, paths)?;
            validate_workflow_agent_definitions(&agents, session)?;
            Ok(wf)
        }
    }
}

/// Format the discovered agents into the newline-separated listing substituted
/// into the leader prompt's `{{available_agents}}` slot.
pub(crate) fn format_available_agents(agents: &[(String, std::path::PathBuf)]) -> String {
    if agents.is_empty() {
        return "(no agents discovered — the project has no .awman/Dockerfile.<agent> files)"
            .to_string();
    }
    agents
        .iter()
        .map(|(name, _)| format!("  - {name}"))
        .collect::<Vec<_>>()
        .join("\n")
}

/// Render a configured agent→models map into the newline-separated listing
/// substituted into the leader prompt's `{{available_agents}}` slot (WI-0095 §3).
///
/// Agent names are sorted alphabetically so the leader prompt is deterministic
/// for stable tests and reproducible workflow design; each agent's configured
/// model-list order is preserved.
pub(crate) fn format_agents_with_models(
    map: &std::collections::HashMap<String, Vec<String>>,
) -> String {
    let mut names: Vec<&String> = map.keys().collect();
    names.sort();
    names
        .iter()
        .map(|name| {
            let models = map.get(*name).map(|m| m.join(", ")).unwrap_or_default();
            format!("  - {name}: {models}")
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// What to do with a configured agent that has no `.awman/Dockerfile.<agent>`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum MissingDockerfilePolicy {
    /// Repo-vetted list: a missing Dockerfile is a hard error.
    Fail,
    /// Global list spans repos: skip the entry with a warning.
    SkipWithWarning,
}

/// Build the effective (normalized) agent→models map for a dynamic workflow
/// from a configured `agentsToModels`, validating each configured agent
/// against the set of discovered Dockerfile agents (WI-0095 §2, WI 0150 §2).
///
/// Matching is case-insensitive as a compatibility aid, but the returned map is
/// always keyed by the lowercase agent name; the config file is never silently
/// rewritten. Fails with a single descriptive error when two configured keys
/// collapse to the same discovered agent after case folding, and — under
/// [`MissingDockerfilePolicy::Fail`] — when any configured agent has no
/// Dockerfile. Under [`MissingDockerfilePolicy::SkipWithWarning`] such agents
/// are dropped with one warning each, and the returned map may be EMPTY,
/// which the caller treats as "fall back to discovery". `key_label` is what
/// messages call the map (`workflows.dynamic.agentsToModels`,
/// `dynamicWorkflows.agentsToModels`, `squad.agentsToModels`). Case-folded
/// matches and skips are appended to `warnings` for the caller to surface.
pub(crate) fn build_effective_agents_to_models(
    configured: &std::collections::HashMap<String, Vec<String>>,
    available_agents: &[(String, std::path::PathBuf)],
    policy: MissingDockerfilePolicy,
    key_label: &str,
    warnings: &mut Vec<String>,
) -> Result<std::collections::HashMap<String, Vec<String>>, CommandError> {
    use std::collections::HashMap;

    // lowercased discovered name → discovered name as spelled by the Dockerfile
    let mut discovered: HashMap<String, &str> = HashMap::new();
    for (name, _) in available_agents {
        discovered.insert(name.to_ascii_lowercase(), name.as_str());
    }

    let mut effective: HashMap<String, Vec<String>> = HashMap::new();
    let mut missing: Vec<String> = Vec::new();
    // lowercase name → the configured key that produced it (dup detection)
    let mut claimed: HashMap<String, String> = HashMap::new();

    // Deterministic iteration over configured keys for stable errors/warnings.
    let mut configured_keys: Vec<&String> = configured.keys().collect();
    configured_keys.sort();

    for key in configured_keys {
        let models = configured.get(key).expect("key drawn from same map");
        let folded = key.to_ascii_lowercase();
        match discovered.get(&folded) {
            Some(found) => {
                if let Some(prev) = claimed.get(&folded) {
                    return Err(CommandError::Other(format!(
                        "{key_label} contains keys {prev:?} and {key:?} that both refer to the \
                         discovered agent {found:?} after case folding; remove one so model \
                         lists are not ambiguously merged."
                    )));
                }
                claimed.insert(folded.clone(), key.clone());
                if key.as_str() != *found {
                    warnings.push(format!(
                        "{key_label} key {key:?} matched discovered agent {found:?} only after \
                         case folding; the workflow will use {folded:?}."
                    ));
                }
                effective.insert(folded, models.clone());
            }
            None => missing.push(key.clone()),
        }
    }

    if missing.is_empty() {
        return Ok(effective);
    }
    match policy {
        MissingDockerfilePolicy::SkipWithWarning => {
            for agent in &missing {
                warnings.push(format!(
                    "global {key_label}: skipping '{agent}' — no Dockerfile in this repo"
                ));
            }
            Ok(effective)
        }
        MissingDockerfilePolicy::Fail => {
            let mut available_names: Vec<String> =
                available_agents.iter().map(|(n, _)| n.clone()).collect();
            available_names.sort();
            Err(CommandError::Other(format!(
                "{key_label} references agents that have no Dockerfile in this repo: [{}].\n\
                 Available agents: [{}].\nRun init for each missing agent before retrying:\n{}\n\
                 Or remove it from agentsToModels.",
                missing.join(", "),
                available_names.join(", "),
                missing_agent_init_actions(&missing)
            )))
        }
    }
}

/// The `{{available_agents}}` section of the dynamic leader prompt, from the
/// resolved `agentsToModels` (WI 0150 §2): a repo map (either key) keeps the
/// hard missing-Dockerfile error; a global map skips agents this repo has no
/// Dockerfile for, and falls back to Dockerfile discovery when it skips them
/// all. With no map at all, discovery as before. Returns the section and the
/// warnings to emit.
pub(crate) fn agents_section_for_leader(
    resolved: &ResolvedDynamicWorkflows,
    available_agents: &[(String, std::path::PathBuf)],
) -> Result<(String, Vec<String>, Vec<String>), CommandError> {
    let mut warnings = Vec::new();
    let Some(map) = &resolved.agents_to_models else {
        return Ok((
            format_available_agents(available_agents),
            available_agents
                .iter()
                .map(|(name, _)| name.clone())
                .collect(),
            warnings,
        ));
    };
    let key_label = "workflows.dynamic.agentsToModels".to_string();
    let policy = match map.source {
        DynamicWorkflowsSource::Global => MissingDockerfilePolicy::SkipWithWarning,
        _ => MissingDockerfilePolicy::Fail,
    };
    let effective = build_effective_agents_to_models(
        &map.value,
        available_agents,
        policy,
        &key_label,
        &mut warnings,
    )?;
    if effective.is_empty() {
        warnings.push(format!(
            "global {key_label}: no listed agent has a Dockerfile in this repo; falling back to \
             Dockerfile discovery"
        ));
        return Ok((
            format_available_agents(available_agents),
            available_agents
                .iter()
                .map(|(name, _)| name.clone())
                .collect(),
            warnings,
        ));
    }
    let mut agents: Vec<_> = effective.keys().cloned().collect();
    agents.sort();
    Ok((format_agents_with_models(&effective), agents, warnings))
}

/// Resolve the unique set of agent names a workflow will launch, using the same
/// precedence as `WorkflowEngine::resolve_agent` (step → workflow → session
/// default), and validate that each has a project Dockerfile. On success
/// returns the set of resolved agents; on failure returns a human-readable
/// setup error with the init remedy. Call outside the leader repair loop:
/// the leader is not allowed to create project Dockerfiles (WI 0148).
pub(crate) fn resolve_and_validate_workflow_agents(
    workflow: &Workflow,
    session: &Session,
    paths: &crate::data::RepoDockerfilePaths,
) -> Result<Vec<String>, String> {
    let resolved = validate_workflow_agent_dockerfiles(workflow, session, paths)?;
    validate_workflow_agent_definitions(&resolved, session)?;
    Ok(resolved)
}

/// Read-only project-file check, independent of custom-agent trust prompts.
pub(crate) fn validate_workflow_agent_dockerfiles(
    workflow: &Workflow,
    session: &Session,
    paths: &crate::data::RepoDockerfilePaths,
) -> Result<Vec<String>, String> {
    let resolved = resolve_workflow_agents(workflow, session, paths)?;
    validate_agent_dockerfiles(&resolved, paths, "workflow.toml")?;
    Ok(resolved)
}

/// Check only the agents known before generation. A global model map spans
/// repositories and keeps its skip-with-warning policy (WI 0150); a repo map
/// explicitly selects agents for this project and must be fully prepared.
pub(crate) fn validate_dynamic_agent_dockerfiles(
    session: &Session,
    flags: &ExecWorkflowCommandFlags,
    dynamic: &ResolvedDynamicWorkflows,
) -> Result<(), CommandError> {
    let (leader, _) = resolve_leader_model(flags, session, dynamic)?;
    let mut agents = vec![leader.as_str().to_string()];
    if let Some(map) = &dynamic.agents_to_models {
        if map.source != DynamicWorkflowsSource::Global {
            agents.extend(map.value.keys().map(|name| name.to_ascii_lowercase()));
        }
    }
    let paths = crate::data::RepoDockerfilePaths::new(workflow_setup_root(session));
    validate_agent_dockerfiles(&agents, &paths, "dynamic workflow").map_err(|error| {
        let error = CommandError::Other(error);
        if !paths.agent_dockerfile(leader.as_str()).is_file() {
            attribute_leader_error(dynamic, error)
        } else {
            error
        }
    })
}

fn missing_agent_init_actions(missing: &[String]) -> String {
    missing
        .iter()
        .map(|agent| {
            format!(
                "  POST /v1/worker/commands {{\"subcommand\":\"init\",\"args\":[\"--agent\",\"{agent}\"]}} / awman init --agent {agent}"
            )
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn validate_agent_dockerfiles(
    agents: &[String],
    paths: &crate::data::RepoDockerfilePaths,
    context: &str,
) -> Result<(), String> {
    for agent in agents {
        crate::data::session::AgentName::new(agent).map_err(|e| e.to_string())?;
    }
    let mut missing: Vec<String> = agents
        .iter()
        .filter(|agent| !paths.agent_dockerfile(agent).is_file())
        .cloned()
        .collect();
    missing.sort();
    missing.dedup();
    if missing.is_empty() {
        return Ok(());
    }
    let mut message = format!("{context} references agents with no Dockerfile in the project:\n");
    for agent in &missing {
        message.push_str(&format!(
            "  - \"{agent}\" (expected .awman/Dockerfile.{agent})\n"
        ));
    }
    message.push_str("Run init for each missing agent before retrying:\n");
    message.push_str(&missing_agent_init_actions(&missing));
    Err(message)
}

fn resolve_workflow_agents(
    workflow: &Workflow,
    session: &Session,
    paths: &crate::data::RepoDockerfilePaths,
) -> Result<Vec<String>, String> {
    let workflow_default = workflow.agent.as_deref();
    let session_default = session.default_agent().map(|a| a.as_str().to_string());

    let mut resolved: Vec<String> = Vec::new();
    for step in &workflow.steps {
        let agent = step
            .agent
            .as_deref()
            .or(workflow_default)
            .or(session_default.as_deref());
        match agent {
            Some(a) => {
                if !resolved.iter().any(|r| r == a) {
                    resolved.push(a.to_string());
                }
            }
            None => {
                let available = paths.discover_agent_dockerfiles();
                let names: Vec<String> = available.into_iter().map(|(n, _)| n).collect();
                return Err(format!(
                    "step '{}' resolves to no agent: it sets no agent, the workflow sets no \
                     default agent, and the session has no default agent. Add a workflow-level \
                     `agent` field. Available agents: {}",
                    step.name,
                    if names.is_empty() {
                        "(none)".to_string()
                    } else {
                        names.join(", ")
                    },
                ));
            }
        }
    }

    Ok(resolved)
}

fn validate_workflow_agent_definitions(agents: &[String], session: &Session) -> Result<(), String> {
    for name in agents {
        let agent = crate::data::session::AgentName::new(name).map_err(|e| e.to_string())?;
        crate::engine::agent::AgentRegistry::resolve_for_session(session, &agent)
            .map_err(|e| e.to_string())?;
    }
    Ok(())
}

pub(crate) trait BuildOutputTarget: Send + Sync {
    /// A build for `image` is actually starting (never called when the image
    /// already exists).
    fn begin(&mut self, image: &str);
    /// One line of raw build output.
    fn line(&mut self, line: &str);
    /// The build ended; `error` is `Some` on failure.
    fn finish(&mut self, image: &str, error: Option<&str>);
}

struct StepImageSink<'a, 'b> {
    sink: &'a mut dyn UserMessageSink,
    build_output: Option<&'b mut dyn BuildOutputTarget>,
}
impl UserMessageSink for StepImageSink<'_, '_> {
    fn write_message(&mut self, message: UserMessage) {
        self.sink.write_message(message);
    }
    fn replay_queued(&mut self) {
        self.sink.replay_queued();
    }
    fn report_image_stale(&mut self, warning: &crate::data::execution_event::ImageStaleWarning) {
        self.sink.report_image_stale(warning);
    }
}
impl crate::engine::image_prep::ImagePreparationSink for StepImageSink<'_, '_> {
    fn report_step(
        &mut self,
        step: &crate::data::setup_step::SetupStep,
        status: crate::data::step_status::StepStatus,
    ) {
        self.write_message(UserMessage {
            level: MessageLevel::Info,
            text: format!("{step}: {}", status.label()),
        });
    }
    fn build_started(&mut self, tag: &str) {
        self.write_message(UserMessage {
            level: MessageLevel::Info,
            text: format!("Building image {tag}…"),
        });
        if let Some(target) = self.build_output.as_mut() {
            target.begin(tag);
        }
    }
    fn build_output(&mut self, line: &str) {
        match self.build_output.as_mut() {
            Some(target) => target.line(line),
            None => self.sink.write_message(UserMessage {
                level: MessageLevel::Info,
                text: line.into(),
            }),
        }
    }
    fn build_finished(&mut self, tag: &str, error: Option<&str>) {
        if let Some(target) = self.build_output.as_mut() {
            target.finish(tag, error);
        }
        self.write_message(UserMessage {
            level: if error.is_some() {
                MessageLevel::Error
            } else {
                MessageLevel::Info
            },
            text: match error {
                Some(error) => format!("Failed to build image {tag}: {error}"),
                None => format!("Built image {tag}."),
            },
        });
    }
}

/// Rebuild the named project image and the agent images of `agents` when
/// their `dev.awman.inputs` label does not match `session`'s working tree
/// (WI 0163), once per preflight rather than once per agent so a failing
/// project build is attempted once. Build runtimes only; a lease session's
/// content-keyed tags are left to lease provisioning.
///
/// Each agent's Dockerfile is provisioned first, so a changed agent
/// definition is hashed as it will be built. A failed rebuild keeps the
/// previous image and is reported through
/// [`UserMessageSink::report_image_stale`]; missing images are left to
/// [`ensure_agent_image`]. Squad task workspaces use their `squad-<slug>`
/// stem through the ordinary named tags.
pub(crate) async fn refresh_stale_workflow_images(
    engines: &Engines,
    session: &Session,
    agents: &[String],
    sink: &mut dyn UserMessageSink,
    build_output: Option<&mut dyn BuildOutputTarget>,
) -> Result<crate::engine::agent::image_freshness::StaleImageRefresh, CommandError> {
    use crate::engine::agent::image_freshness::SessionImageInputs;
    if session.lease_images().is_some()
        || engines.runtime.capabilities().image_acquisition
            != crate::engine::agent_runtime::ImageAcquisition::Build
    {
        return Ok(Default::default());
    }
    let setup_root = workflow_setup_root(session);
    let git_root = setup_root.as_path();
    let paths = crate::data::RepoDockerfilePaths::new(git_root);
    let project_tag = session.project_image_tag();
    let mut agents = agents.to_vec();
    agents.sort();
    agents.dedup();
    for agent in &agents {
        let name =
            crate::data::session::AgentName::new(agent.as_str()).map_err(EngineError::Data)?;
        let definition = engines.agent_engine.resolve_definition(session, &name)?;
        let sync =
            crate::engine::agent::provision_agent_dockerfile(&definition, &paths, &project_tag)
                .await?;
        for warning in sync.warnings {
            sink.write_message(UserMessage {
                level: MessageLevel::Warning,
                text: warning,
            });
        }
    }
    let inputs = if session.project().is_some() {
        // The pinned setup root names, labels and builds the image family.
        SessionImageInputs::for_session(session)?
    } else {
        SessionImageInputs::for_repo(git_root, &session.effective_config())?
    };
    prepare_workflow_images_at(
        engines,
        &inputs,
        &agents,
        crate::engine::agent::image_freshness::MissingImages::Skip,
        sink,
        build_output,
    )
    .await
}

/// The root-explicit form of [`refresh_stale_workflow_images`] (WI 0105):
/// decide and build the project image and `agents`' images from `inputs`
/// (an explicit image root and project Dockerfile, not the session's), with
/// the same sink and build-output routing. Agent recipes must already be
/// provisioned under `inputs.git_root`. With [`MissingImages::Build`] a
/// missing image is built too and a failed build of one is an error; a
/// failed refresh of an installed image keeps it and reports
/// `image_stale` either way.
///
/// [`MissingImages::Build`]: crate::engine::agent::image_freshness::MissingImages::Build
pub(crate) async fn prepare_workflow_images_at(
    engines: &Engines,
    inputs: &crate::engine::agent::image_freshness::SessionImageInputs,
    agents: &[String],
    missing: crate::engine::agent::image_freshness::MissingImages,
    sink: &mut dyn UserMessageSink,
    build_output: Option<&mut dyn BuildOutputTarget>,
) -> Result<crate::engine::agent::image_freshness::StaleImageRefresh, CommandError> {
    let mut sink = StepImageSink { sink, build_output };
    Ok(
        crate::engine::agent::image_freshness::prepare_session_images(
            engines.runtime.clone(),
            inputs,
            agents,
            missing,
            &mut sink,
        )
        .await?,
    )
}

/// Ensure a Dockerfile-backed agent image is available for a container runtime,
/// building it from `.awman/Dockerfile.<agent>` when missing (WI-0092 §9b).
/// A missing Dockerfile is a hard error; a build failure is a hard error and
/// is never routed through the repair loop.
pub(crate) async fn ensure_agent_image(
    engines: &Engines,
    git_root: &std::path::Path,
    paths: &crate::data::RepoDockerfilePaths,
    agent: &str,
    session: &crate::data::session::Session,
    sink: &mut dyn UserMessageSink,
) -> Result<(), CommandError> {
    ensure_agent_image_with_build_output(engines, git_root, paths, agent, session, sink, None).await
}

/// Import the image a workflow or squad step needs. If Apple Containers has
/// lost image content and the matching builtin builder is enabled, rebuild
/// once and retry before starting the step.
async fn import_agent_image_for_step(
    runtime: std::sync::Arc<dyn crate::engine::agent_runtime::AgentRuntimeEngine>,
    git_root: &std::path::Path,
    agent: &str,
    session: &crate::data::session::Session,
    definition: crate::engine::agent::ResolvedAgent,
    sink: &mut dyn UserMessageSink,
    build_output: Option<&mut dyn BuildOutputTarget>,
) -> Result<(), CommandError> {
    // The context's default agent is the session's configured one, not the
    // agent being prepared: a non-default agent must not reuse a
    // single-image default source, exactly as `ready` refuses it.
    let context = crate::engine::image_prep::ImageBuildContext::for_repo(
        git_root,
        &session.effective_config(),
        session.configured_agent().as_str(),
    );
    import_agent_image_in(
        runtime,
        context,
        agent,
        session,
        definition,
        sink,
        build_output,
    )
    .await
}

/// Prepare one agent image on an importing runtime for a squad directory task:
/// the task's own recipe (`project_dockerfile`) is used, never
/// `runtime.dockerfile` from session configuration, and every stale-image
/// warning the preparer reports is returned so the run records it.
pub(crate) async fn import_task_agent_image(
    engines: &Engines,
    root: &std::path::Path,
    project_dockerfile: &std::path::Path,
    agent: &str,
    session: &crate::data::session::Session,
    sink: &mut dyn UserMessageSink,
    build_output: Option<&mut dyn BuildOutputTarget>,
) -> Result<Vec<crate::data::execution_event::ImageStaleWarning>, CommandError> {
    let name = crate::data::session::AgentName::new(agent).map_err(EngineError::Data)?;
    let definition = engines.agent_engine.resolve_definition(session, &name)?;
    let context = crate::engine::image_prep::ImageBuildContext {
        git_root: root.to_path_buf(),
        project_dockerfile: project_dockerfile.to_path_buf(),
        default_agent: session.configured_agent().as_str().to_string(),
    };
    let mut collecting = CollectStale {
        sink,
        warnings: Vec::new(),
    };
    import_agent_image_in(
        engines.runtime.clone(),
        context,
        agent,
        session,
        definition,
        &mut collecting,
        build_output,
    )
    .await?;
    Ok(collecting.warnings)
}

/// Forwards everything and keeps each stale-image warning.
struct CollectStale<'a> {
    sink: &'a mut dyn UserMessageSink,
    warnings: Vec<crate::data::execution_event::ImageStaleWarning>,
}
impl UserMessageSink for CollectStale<'_> {
    fn write_message(&mut self, message: UserMessage) {
        self.sink.write_message(message);
    }
    fn replay_queued(&mut self) {
        self.sink.replay_queued();
    }
    fn report_image_stale(&mut self, warning: &crate::data::execution_event::ImageStaleWarning) {
        self.warnings.push(warning.clone());
        self.sink.report_image_stale(warning);
    }
}

async fn import_agent_image_in(
    runtime: std::sync::Arc<dyn crate::engine::agent_runtime::AgentRuntimeEngine>,
    context: crate::engine::image_prep::ImageBuildContext,
    agent: &str,
    session: &crate::data::session::Session,
    definition: crate::engine::agent::ResolvedAgent,
    sink: &mut dyn UserMessageSink,
    build_output: Option<&mut dyn BuildOutputTarget>,
) -> Result<(), CommandError> {
    use crate::engine::image_prep::AgentImagePreparer;
    let git_root = context.git_root.clone();
    let git_root = git_root.as_path();
    let mut preparer = AgentImagePreparer::new(
        session.effective_config().builtin_settings()?,
        runtime,
        crate::data::fs::data_paths::data_home(session.effective_config().env())?.into(),
        context,
    )
    .with_definition_env(session.env().clone())
    .with_definition(definition);
    let tag = if session.project().is_some() {
        // The pinned setup root names the family the launch will ask for; a
        // project-owned folder never takes a repository-style identity.
        preparer = preparer.with_setup_root(session.setup_root());
        session.agent_image_tag(agent)
    } else {
        crate::data::image_tags::agent_image_tag(git_root, agent)
    };
    prepare_importing_step_with_recovery(preparer, &tag, agent, sink, build_output).await
}

async fn prepare_importing_step_with_recovery(
    mut preparer: crate::engine::image_prep::AgentImagePreparer,
    tag: &str,
    agent: &str,
    sink: &mut dyn UserMessageSink,
    build_output: Option<&mut dyn BuildOutputTarget>,
) -> Result<(), CommandError> {
    use crate::engine::image_prep::{AgentImageRequest, BuildPolicy};
    let policy = preparer.missing_image_policy(tag, agent, BuildPolicy::ImportOnly)?;
    let mut sink = StepImageSink { sink, build_output };
    let result = preparer
        .prepare(&AgentImageRequest { tag, agent, policy }, &mut sink)
        .await?;
    if let crate::data::step_status::StepStatus::Failed(error) = &result.build {
        return Err(CommandError::Other(format!(
            "failed to build image for agent '{agent}': {error}"
        )));
    }
    if result.import_failure
        == Some(crate::data::ready_image::ReadyImageImportFailure::AppleContentMissing)
        && preparer.missing_image_plan(tag, agent)
            == crate::data::ready_image::ReadyImagePlan::BuildAndImport
    {
        sink.write_message(UserMessage {
            level: MessageLevel::Warning,
            text: format!(
                "Apple Containers is missing content for agent '{agent}'; rebuilding its image before starting the step"
            ),
        });
        let repaired = preparer
            .prepare(
                &AgentImageRequest {
                    tag,
                    agent,
                    policy: BuildPolicy::Ready {
                        build: true,
                        no_cache: true,
                        refresh: false,
                    },
                },
                &mut sink,
            )
            .await?;
        if let crate::data::step_status::StepStatus::Failed(error) = repaired.build {
            return Err(CommandError::Other(format!(
                "failed to rebuild image for agent '{agent}': {error}"
            )));
        }
        if let crate::data::step_status::StepStatus::Failed(error) = repaired.import {
            return Err(CommandError::Other(format!(
                "failed to import rebuilt image for agent '{agent}': {error}"
            )));
        }
        return Ok(());
    }
    match result.import {
        crate::data::step_status::StepStatus::Failed(error) => {
            Err(CommandError::Other(if result.source_kind.is_some() {
                format!("failed to import image for agent '{agent}': {error}")
            } else {
                error
            }))
        }
        // A step needs this agent's image. `ready` may skip a non-default
        // agent whose default source names a single image (it is optional
        // there); a workflow step running that agent cannot.
        crate::data::step_status::StepStatus::Warn(reason) => Err(CommandError::Other(format!(
            "cannot import image for agent '{agent}': {reason}"
        ))),
        _ => Ok(()),
    }
}

/// [`ensure_agent_image`] with the raw build output optionally redirected to a
/// [`BuildOutputTarget`] instead of streaming through `sink`. Lifecycle
/// messages still go to `sink` either way.
pub(crate) async fn ensure_agent_image_with_build_output(
    engines: &Engines,
    git_root: &std::path::Path,
    paths: &crate::data::RepoDockerfilePaths,
    agent: &str,
    session: &crate::data::session::Session,
    sink: &mut dyn UserMessageSink,
    mut build_output: Option<&mut dyn BuildOutputTarget>,
) -> Result<(), CommandError> {
    if let Some(images) = session.lease_images() {
        return if images.agents.contains_key(agent) {
            Ok(())
        } else {
            Err(CommandError::Other(format!("agent '{agent}' was not provisioned for this lease; include it in the workflow agent pool")))
        };
    }
    let name = crate::data::session::AgentName::new(agent).map_err(EngineError::Data)?;
    let definition = engines.agent_engine.resolve_definition(session, &name)?;
    if engines.runtime.capabilities().image_acquisition
        == crate::engine::agent_runtime::ImageAcquisition::Import
    {
        let runtime = engines.runtime.clone();
        return import_agent_image_for_step(
            runtime,
            git_root,
            agent,
            session,
            definition,
            sink,
            build_output,
        )
        .await;
    }
    let runtime = engines
        .require_container_runtime()
        .map_err(CommandError::from)?;
    let dockerfile = paths.agent_dockerfile(agent);
    let named = session.project().is_some();
    let project_tag = if named {
        session.project_image_tag()
    } else {
        crate::data::image_tags::project_image_tag(git_root)
    };
    let sync =
        crate::engine::agent::provision_agent_dockerfile(&definition, paths, &project_tag).await?;
    for warning in &sync.warnings {
        sink.write_message(UserMessage {
            level: MessageLevel::Warning,
            text: warning.clone(),
        });
    }
    if !dockerfile.exists() {
        return Err(CommandError::Other(format!(
            "agent '{agent}' has no Dockerfile (expected {})",
            dockerfile.display()
        )));
    }
    let tag = if named {
        session.agent_image_tag(agent)
    } else {
        crate::data::image_tags::agent_image_tag(git_root, agent)
    };
    if runtime.image_exists(&tag) {
        if sync.definition_changed() && definition.is_custom() {
            sink.write_message(UserMessage { level: MessageLevel::Warning, text: format!("agent definition '{agent}' changed since its image was built; run 'awman ready --agent {agent} --build'") });
        }
        return Ok(());
    }
    sink.write_message(UserMessage {
        level: MessageLevel::Info,
        text: format!("Building image for agent '{agent}' ({tag})…"),
    });
    if let Some(target) = build_output.as_mut() {
        target.begin(&tag);
    }
    let request = if named {
        // Project-owned setup builds with exactly the project folder as context.
        crate::engine::container::BuildRequest::for_setup_root(
            &tag,
            &dockerfile,
            &session.setup_root(),
            false,
        )?
    } else {
        crate::engine::container::BuildRequest::runtime(&tag, &dockerfile, git_root, false)
    };
    let build_result = runtime
        .build_image(&request, &mut |line: &str| match build_output.as_mut() {
            Some(target) => target.line(line),
            None => sink.write_message(UserMessage {
                level: MessageLevel::Info,
                text: line.to_string(),
            }),
        })
        .map_err(|e| {
            let reason = crate::engine::agent::custom_build_failure(&definition, e);
            CommandError::Other(format!(
                "failed to build image for agent '{agent}' from {}: {reason}",
                dockerfile.display()
            ))
        });
    if let Some(target) = build_output.as_mut() {
        target.finish(
            &tag,
            build_result
                .as_ref()
                .err()
                .map(|e| e.to_string())
                .as_deref(),
        );
    }
    build_result?;
    sink.write_message(UserMessage {
        level: MessageLevel::Info,
        text: format!("Built image for agent '{agent}'."),
    });
    Ok(())
}

#[cfg(test)]
mod dynamic_flag_tests {
    use super::*;

    fn dynamic_flags(work_item: Option<&str>) -> ExecWorkflowCommandFlags {
        ExecWorkflowCommandFlags {
            prerequisites: Default::default(),
            squad_task_prerequisites: None,
            workflow: None,
            work_item: work_item.map(str::to_string),
            non_interactive: true,
            plan: false,
            allow_docker: false,
            worktree: true,
            yolo: true,
            yolo_authorized: true,
            auto: false,
            agent: None,
            model: None,
            launch_mode: None,
            overlay: Vec::new(),
            agent_flags: None,
            max_concurrent: None,
            dynamic: true,
            leader: None,
            on_dirty_merge_target: None,
            on_merge_failure: None,
            on_existing_worktree: None,
        }
    }

    #[test]
    fn dynamic_preflight_accepts_an_inline_work_item_in_place_of_the_flag() {
        // The CLI still requires `--work-item`...
        let error = validate_dynamic_flags(&dynamic_flags(None), false).unwrap_err();
        assert!(error.to_string().contains("--dynamic requires --work-item"));
        // ...an API command that carries `work_item` does not need one.
        validate_dynamic_flags(&dynamic_flags(None), true).unwrap();
        validate_dynamic_flags(&dynamic_flags(Some("github:7")), false).unwrap();
        // Every other rule still applies with inline input.
        let mut flags = dynamic_flags(None);
        flags.plan = true;
        assert!(validate_dynamic_flags(&flags, true).is_err());
    }

    /// WI 0113: the submit-time leader window is described by the agent and
    /// model `--leader` or `defaultLeader` resolve to, never by `--agent`.
    #[test]
    fn a_resolved_leader_override_describes_the_submitted_leader_window() {
        use crate::command::commands::agent_setup::HasAgentFrontend;
        use crate::command::commands::exec_workflow::dynamic::leader_launch_facts;
        use crate::command::dispatch::{catalogue::CommandCatalogue, parsed_input};
        use crate::command::instance::feeds::{ContainerSlotEvent, TabCommandFeeds};
        use crate::command::instance::frontend::{DialogChannels, InstanceCommandFrontend};
        use crate::data::config::agents::LaunchMode;
        use crate::data::config::effective::{Layer, ResolvedDynamicWorkflows, Sourced};
        use crate::data::config::runtime::RuntimeKind;
        use awman_test_support::{TestCase, TestSandbox};

        let s = TestSandbox::for_test(TestCase::component(
            "command::commands::workflow_preflight::dynamic_flag_tests::a_resolved_leader_override_describes_the_submitted_leader_window",
        ));
        let session = Session::open_at_directory_root(s.work(), Default::default()).unwrap();
        let mut by_flag = dynamic_flags(Some("github:7"));
        by_flag.agent = Some("claude".into());
        by_flag.leader = Some("codex::gpt-5".into());
        let mut by_config = dynamic_flags(Some("github:7"));
        by_config.agent = Some("claude".into());
        by_config.model = Some("ignored-for-the-leader".into());
        let configured = |leader: Option<&str>| ResolvedDynamicWorkflows {
            default_leader: leader.map(|value| Sourced {
                value: value.into(),
                source: Layer::Repo,
            }),
            agents_to_models: None,
            guidance: Vec::new(),
            guidance_counts: Default::default(),
        };
        for (flags, resolved, expected) in [
            (by_flag, configured(Some("gemini::pro")), ("codex", "gpt-5")),
            (
                by_config,
                configured(Some("gemini::pro")),
                ("gemini", "pro"),
            ),
        ] {
            let (agent, model) = resolve_leader_model(&flags, &session, &resolved).unwrap();
            let feeds = TabCommandFeeds::new();
            let submitted = feeds.container.launch_id();
            let (requests, _requests_rx) = std::sync::mpsc::channel();
            let (_responses, responses_rx) = std::sync::mpsc::channel();
            let (stdout, _stdout_rx) = tokio::sync::mpsc::unbounded_channel();
            let (stdin_tx, stdin_rx) = tokio::sync::mpsc::unbounded_channel();
            let mut frontend = InstanceCommandFrontend::new(
                parsed_input::parse(
                    "exec workflow --dynamic --agent claude --work-item github:7",
                    CommandCatalogue::get(),
                )
                .unwrap(),
                DialogChannels::new(requests, responses_rx),
                crate::engine::agent_runtime::frontend::AgentIo {
                    stdout: stdout.clone(),
                    stderr: stdout,
                    stdin_tx,
                    stdin_rx,
                    resize: None,
                    initial_size: None,
                },
                feeds.clone(),
            );
            frontend.report_launch(leader_launch_facts(
                &agent,
                model.as_deref(),
                Some(RuntimeKind::Docker),
                LaunchMode::Stdio,
                "leader",
            ));
            let events: Vec<_> = feeds.container.events.lock().unwrap().drain(..).collect();
            let [ContainerSlotEvent::LaunchDescribed { launch }] = &events[..] else {
                panic!("the submitted leader window is described in place");
            };
            assert_eq!(launch.launch_id, submitted);
            let identity = launch.facts.subject.agent().expect("an agent");
            assert_eq!(
                (identity.name.as_str(), identity.model.as_deref()),
                (expected.0, Some(expected.1))
            );
            assert_eq!(launch.facts.runtime, Some(RuntimeKind::Docker));
            assert_eq!(launch.facts.step.as_deref(), Some("leader"));
        }
        s.finish();
    }
}
