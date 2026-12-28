//! Checks and resolutions a workflow run makes before the engine exists.
//!
//! Decision Q13 (WI 0114 F-51): the helpers `squad/evaluation.rs` imports live
//! here rather than inside `exec_workflow`, so the squad evaluator does not
//! reach into the command it is a sibling of. Every one of them answers a
//! question about a *workflow*, not about this invocation of `exec workflow`:
//! which agents it will launch, whether their images exist, whether its flag
//! combination is coherent, and how to render the answer when it is not.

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

/// Validate the `--dynamic` / `--leader` flag relationships before any IO.
/// Runs for every `exec workflow` invocation (dynamic or not). The non-dynamic
/// missing-`workflow`-path error is handled separately in the dispatcher so the
/// existing missing-required-argument message is preserved.
pub(crate) fn validate_dynamic_flags(
    flags: &ExecWorkflowCommandFlags,
    has_inline_work_item: bool,
) -> Result<(), CommandError> {
    let invalid = |flag: &str, reason: &str| CommandError::InvalidFlagValue {
        command: vec!["exec".into(), "workflow".into()],
        flag: flag.into(),
        reason: reason.into(),
    };
    if flags.dynamic && flags.workflow.is_some() {
        return Err(invalid(
            "dynamic",
            "cannot specify a workflow file path with --dynamic; the path is created \
             automatically",
        ));
    }
    if flags.leader.is_some() && !flags.dynamic {
        return Err(invalid("leader", "--leader is only valid with --dynamic"));
    }
    // A pushed inline work item (API `work_item`) stands in for `--work-item`.
    if flags.dynamic && flags.work_item.is_none() && !has_inline_work_item {
        return Err(invalid("dynamic", "--dynamic requires --work-item"));
    }
    if flags.dynamic && flags.plan {
        return Err(invalid(
            "plan",
            "--dynamic cannot be used with --plan because dynamic mode enforces --yolo",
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
) -> Result<LeaderChoice, CommandError> {
    // 1. `--leader` flag wins. (Also reflected as the `Flag` source in
    //    `resolved`; parsed here so a malformed flag names the flag.)
    if let Some(raw) = &flags.leader {
        let spec = parse_leader_flag(raw)?;
        let agent =
            crate::data::session::AgentName::new(&spec.agent).map_err(CommandError::from)?;
        return Ok(LeaderChoice {
            agent,
            model: Some(spec.model),
            origin: LeaderOrigin::default(),
        });
    }
    // 2. The configured default leader. Already validated at config load;
    //    re-parsed here to construct the leader selection. Errors name the key
    //    and file the user wrote.
    if let Some(leader) = configured_default_leader(resolved, LeaderScope::Dynamic)? {
        return Ok(leader);
    }
    // 3 & 4. `--model` + default-agent fallback (WI-0092 behavior).
    let agent = LaunchPolicy::for_session(session).resolve_agent(&flags.agent)?;
    Ok(LeaderChoice {
        agent,
        model: flags.model.clone(),
        origin: LeaderOrigin::default(),
    })
}

/// How a configured default leader is rewritten in its invocation's scope.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum LeaderScope {
    Dynamic,
    Supplied {
        rewrite: String,
        choose_another: String,
    },
}

const DEFAULT_LEADER_KEY: &str = "workflows.dynamic.defaultLeader";

impl LeaderScope {
    /// The fix for a `defaultLeader` set in `source` that cannot be used,
    /// as the full command that changes the value this run reads.
    fn rewrite(&self, source: DynamicWorkflowsSource) -> String {
        use DynamicWorkflowsSource as Layer;
        let set =
            |scope: &str| format!("`awman config set {DEFAULT_LEADER_KEY} <agent::model> {scope}`");
        match (source, self) {
            (Layer::Env, _) => {
                "change the `AWMAN_WORKFLOWS_DYNAMIC_DEFAULT_LEADER` environment variable".into()
            }
            (Layer::Set, _) => format!("change the `--set {DEFAULT_LEADER_KEY}=…` you passed"),
            (Layer::Flag, _) => "pass a valid `--leader <agent::model>`".into(),
            (_, Self::Supplied { rewrite, .. }) => rewrite.clone(),
            (Layer::Global, Self::Dynamic) => format!("fix it with {}", set("--global")),
            (Layer::Project, Self::Dynamic) => {
                format!("fix it with {}", set("--project <name>"))
            }
            (_, Self::Dynamic) => format!("fix it with {}", set("--repo")),
        }
    }

    /// The fix for a configured leader that was refused: choose another.
    fn choose_another(&self) -> String {
        match self {
            Self::Dynamic => "choose another for this run with \
                              `awman exec workflow --dynamic --leader <agent::model>`"
                .into(),
            Self::Supplied { choose_another, .. } => choose_another.clone(),
        }
    }
}

/// The configured `workflows.dynamic.defaultLeader` in `resolved`, parsed by
/// the one default-leader rule, for a dynamic run or a squad task (`scope`),
/// with where it was set. A malformed value or agent name is refused as
/// [`CommandError::DefaultLeaderInvalid`], naming the layer it was read from
/// and the command that rewrites it there.
pub(crate) fn configured_default_leader(
    resolved: &ResolvedDynamicWorkflows,
    scope: LeaderScope,
) -> Result<Option<LeaderChoice>, CommandError> {
    let Some(leader) = &resolved.default_leader else {
        return Ok(None);
    };
    let label = leader.source.describe("defaultLeader");
    let (agent, model) =
        parse_default_leader(&label, &scope.rewrite(leader.source), &leader.value)?;
    // `--leader` is the user's own choice for this run: nothing to attribute.
    let origin = LeaderOrigin((leader.source != DynamicWorkflowsSource::Flag).then(|| {
        ConfiguredLeaderOrigin {
            origin: label,
            fix: scope.choose_another(),
        }
    }));
    Ok(Some(LeaderChoice {
        agent,
        model: Some(model),
        origin,
    }))
}

/// The one parse of a configured default leader (`agent::model`). A
/// malformed value or agent name is refused as
/// [`CommandError::DefaultLeaderInvalid`], naming the `origin` it was read
/// from and the `fix` that rewrites it.
fn parse_default_leader(
    origin: &str,
    fix: &str,
    value: &str,
) -> Result<(crate::data::session::AgentName, String), CommandError> {
    let invalid = |reason: String| CommandError::DefaultLeaderInvalid {
        origin: origin.to_string(),
        value: value.to_string(),
        reason,
        fix: fix.to_string(),
    };
    let spec = crate::data::config::leader_spec::LeaderSpec::parse(value)
        .map_err(|_| invalid("not two non-empty parts separated by `::`".into()))?;
    let agent =
        crate::data::session::AgentName::new(&spec.agent).map_err(|e| invalid(e.to_string()))?;
    Ok((agent, spec.model))
}

/// The leader a dynamic run selected ([`resolve_leader_model`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct LeaderChoice {
    pub agent: crate::data::session::AgentName,
    pub model: Option<String>,
    pub origin: LeaderOrigin,
}

/// Where a leader came from: the configured `defaultLeader`'s key and file
/// with the command that chooses another, or nothing for `--leader`, a squad
/// task's own agent and the default agent.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct LeaderOrigin(Option<ConfiguredLeaderOrigin>);

#[derive(Debug, Clone, PartialEq, Eq)]
struct ConfiguredLeaderOrigin {
    origin: String,
    fix: String,
}

impl LeaderOrigin {
    /// Name the configured leader's key and file on an error that arose for
    /// the leader itself (its trust review, Dockerfile, admission or image),
    /// so a user whose global `defaultLeader` names an agent this repo lacks
    /// sees where it came from and how to choose another. The error keeps
    /// its class, stage and code. A `--leader` (or no configured leader)
    /// leaves the error as is.
    pub(crate) fn attribute(&self, error: CommandError) -> CommandError {
        match &self.0 {
            Some(configured) => CommandError::LeaderConfigured {
                origin: configured.origin.clone(),
                fix: configured.fix.clone(),
                error: Box::new(error),
            },
            None => error,
        }
    }
}

/// Load and admit a leader's `workflow.toml`, returning it with its agents as
/// admission admitted them. Every error is returned to the
/// leader's repair loop, so the leader can correct what it got wrong:
/// everything [`WorkflowAdmission::check`] refuses (repository selectors and
/// context scopes, unknown agents, runtime, access, transport, settings
/// profiles, agent modes, a lease's workflow policy, a named project's
/// plan). Missing project Dockerfiles are setup failures, checked outside
/// the repair loop ([`validate_workflow_agent_dockerfiles`]): a leader cannot
/// fix them.
///
/// [`WorkflowAdmission::check`]: crate::command::commands::workflow_admission::WorkflowAdmission::check
#[cfg(test)]
pub(crate) async fn validate_generated_workflow(
    generated_path: &std::path::Path,
    admission: &crate::command::commands::workflow_admission::WorkflowAdmission<'_>,
    sink: &mut (dyn UserMessageSink + Send),
) -> Result<
    (
        Workflow,
        Vec<crate::command::commands::workflow_admission::WorkflowAgent>,
    ),
    CommandError,
> {
    let generated = load_generated_workflow(generated_path, admission).await?;
    admit_generated_workflow(generated, admission, sink)
}

/// A leader's `workflow.toml`, read and with its agents' definitions
/// resolved on the blocking pool, ready for [`admit_generated_workflow`].
pub(crate) struct GeneratedWorkflow {
    workflow: Workflow,
    definitions: crate::command::commands::workflow_admission::AgentDefinitions,
}

/// The blocking half of [`validate_generated_workflow`]: read the file and
/// resolve its agents' definitions, off the executor.
pub(crate) async fn load_generated_workflow(
    generated_path: &std::path::Path,
    admission: &crate::command::commands::workflow_admission::WorkflowAdmission<'_>,
) -> Result<GeneratedWorkflow, CommandError> {
    let path = generated_path.to_path_buf();
    let workflow = crate::command::launch::off_executor(move || {
        if !path.exists() {
            return Err(CommandError::WorkflowFileNotFound { path });
        }
        Ok(Workflow::load(&path)?)
    })
    .await?;
    let definitions = admission
        .launched_definitions(&admission.launched(&workflow)?)
        .await?;
    Ok(GeneratedWorkflow {
        workflow,
        definitions,
    })
}

/// The admission half of [`validate_generated_workflow`], which never
/// blocks: what a caller holding its frontend's lock runs.
pub(crate) fn admit_generated_workflow(
    generated: GeneratedWorkflow,
    admission: &crate::command::commands::workflow_admission::WorkflowAdmission<'_>,
    sink: &mut dyn UserMessageSink,
) -> Result<
    (
        Workflow,
        Vec<crate::command::commands::workflow_admission::WorkflowAgent>,
    ),
    CommandError,
> {
    let GeneratedWorkflow {
        workflow,
        mut definitions,
    } = generated;
    let admitted = admission.check(
        &workflow,
        &admission.launched(&workflow)?,
        &mut definitions,
        sink,
    )?;
    Ok((workflow, admitted))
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
/// messages call the map (`workflows.dynamic.agentsToModels`). Case-folded
/// matches and skips are appended to `warnings` for the caller to surface.
pub(crate) fn build_effective_agents_to_models(
    configured: &std::collections::HashMap<String, Vec<String>>,
    available_agents: &[(String, std::path::PathBuf)],
    policy: MissingDockerfilePolicy,
    key_label: &'static str,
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
                    return Err(CommandError::AgentPoolKeysCollide {
                        key_label,
                        first: prev.clone(),
                        second: key.clone(),
                        agent: (*found).to_string(),
                    });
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
            let mut available: Vec<String> =
                available_agents.iter().map(|(n, _)| n.clone()).collect();
            available.sort();
            Err(CommandError::AgentPoolDockerfilesMissing {
                key_label,
                agents: missing,
                available,
            })
        }
    }
}

/// The agents a leader (dynamic or squad) is offered: the
/// `{{available_agents}}` section its prompt shows, the same agents as a
/// list (sorted, lowercase as discovered) that are admitted and prepared
/// before it runs, and the warnings to emit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct OfferedAgents {
    pub section: String,
    pub agents: Vec<String>,
    pub warnings: Vec<String>,
    models: Option<std::collections::HashMap<String, Vec<String>>>,
}

impl OfferedAgents {
    pub(crate) fn exclude(&mut self, agent: &str) {
        self.agents.retain(|name| !name.eq_ignore_ascii_case(agent));
        self.section = if self.agents.is_empty() {
            "(no authenticated agents available for workflow steps)".into()
        } else if let Some(models) = &mut self.models {
            models.remove(&agent.to_ascii_lowercase());
            format_agents_with_models(models)
        } else {
            self.agents
                .iter()
                .map(|name| format!("  - {name}"))
                .collect::<Vec<_>>()
                .join("\n")
        };
    }
}

/// The agents offered to a leader, from a configured agent→models map
/// (`key_label` names it in messages) validated against the discovered
/// Dockerfile agents by `policy`, matched case-insensitively. With no map
/// (or an empty one), every discovered agent. A map whose every entry was
/// skipped falls back to discovery with a warning. What the leader is shown
/// and what is admitted and prepared for it are the one list.
pub(crate) fn offered_agents(
    configured: Option<&std::collections::HashMap<String, Vec<String>>>,
    key_label: &'static str,
    policy: MissingDockerfilePolicy,
    available_agents: &[(String, std::path::PathBuf)],
) -> Result<OfferedAgents, CommandError> {
    let mut warnings = Vec::new();
    let discovery = |warnings| OfferedAgents {
        models: None,
        section: format_available_agents(available_agents),
        agents: available_agents
            .iter()
            .map(|(name, _)| name.clone())
            .collect(),
        warnings,
    };
    let Some(map) = configured.filter(|map| !map.is_empty()) else {
        return Ok(discovery(warnings));
    };
    let effective =
        build_effective_agents_to_models(map, available_agents, policy, key_label, &mut warnings)?;
    if effective.is_empty() {
        warnings.push(format!(
            "global {key_label}: no listed agent has a Dockerfile in this repo; falling back to \
             Dockerfile discovery"
        ));
        return Ok(discovery(warnings));
    }
    let mut agents: Vec<_> = effective.keys().cloned().collect();
    agents.sort();
    Ok(OfferedAgents {
        section: format_agents_with_models(&effective),
        models: Some(effective),
        agents,
        warnings,
    })
}

/// The agents offered to the dynamic leader, from the resolved
/// `agentsToModels` (WI 0150 §2): a repo map (either key) keeps the hard
/// missing-Dockerfile error; a global map skips agents this repo has no
/// Dockerfile for, and falls back to Dockerfile discovery when it skips them
/// all. With no map at all, discovery as before.
pub(crate) fn agents_section_for_leader(
    resolved: &ResolvedDynamicWorkflows,
    available_agents: &[(String, std::path::PathBuf)],
) -> Result<OfferedAgents, CommandError> {
    let map = resolved.agents_to_models.as_ref();
    let policy = match map.map(|map| map.source) {
        Some(DynamicWorkflowsSource::Global) => MissingDockerfilePolicy::SkipWithWarning,
        _ => MissingDockerfilePolicy::Fail,
    };
    offered_agents(
        map.map(|map| &map.value),
        "workflows.dynamic.agentsToModels",
        policy,
        available_agents,
    )
}

/// Every agent a workflow launches (its [`Workflow::launched_agents`] list)
/// has a project Dockerfile. Returns the distinct agents. Call outside the
/// leader repair loop: the leader is not allowed to create project
/// Dockerfiles (WI 0148), so a missing one is a setup error with the init
/// remedy.
pub(crate) fn validate_workflow_agent_dockerfiles(
    launched: &[crate::data::workflow_definition::LaunchedAgent<'_>],
    paths: &crate::data::RepoDockerfilePaths,
) -> Result<Vec<String>, CommandError> {
    let mut resolved: Vec<String> = Vec::new();
    for launched in launched {
        if !resolved.iter().any(|r| r == launched.agent) {
            resolved.push(launched.agent.to_string());
        }
    }
    validate_agent_dockerfiles(&resolved, paths, "workflow.toml")?;
    Ok(resolved)
}

/// Check only the agents known before generation: the `leader`, and a repo
/// model map's agents. A global model map spans repositories and keeps its
/// skip-with-warning policy (WI 0150); a repo map explicitly selects agents
/// for this project and must be fully prepared.
pub(crate) fn validate_dynamic_agent_dockerfiles(
    session: &Session,
    dynamic: &ResolvedDynamicWorkflows,
    leader: &LeaderChoice,
) -> Result<(), CommandError> {
    let mut agents = vec![leader.agent.as_str().to_string()];
    if let Some(map) = &dynamic.agents_to_models {
        if map.source != DynamicWorkflowsSource::Global {
            agents.extend(map.value.keys().map(|name| name.to_ascii_lowercase()));
        }
    }
    let paths = crate::data::RepoDockerfilePaths::new(
        crate::engine::image_prep::image_setup_root(session).path(),
    );
    validate_agent_dockerfiles(&agents, &paths, "dynamic workflow").map_err(|error| {
        if !paths.agent_dockerfile(leader.agent.as_str()).is_file() {
            leader.origin.attribute(error)
        } else {
            error
        }
    })
}

fn validate_agent_dockerfiles(
    agents: &[String],
    paths: &crate::data::RepoDockerfilePaths,
    context: &'static str,
) -> Result<(), CommandError> {
    for agent in agents {
        crate::data::session::AgentName::new(agent)?;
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
    Err(CommandError::AgentDockerfilesMissing {
        context,
        agents: missing,
    })
}

/// Where an image build's raw output stream goes when it is not wanted in the
/// caller's message sink. The squad daemon implements this with a per-build
/// log file so build output never floods the daemon log; `begin`/`finish` are
/// its hooks for the lifecycle messages (including the log file's path) that
/// replace the streamed lines.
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
/// stem through the ordinary named tags. A fired `cancel` stops the builds
/// and ends the refresh with [`CommandError::Aborted`].
#[allow(clippy::too_many_arguments)]
pub(crate) async fn refresh_stale_workflow_images(
    engines: &Engines,
    session: &Session,
    agents: &[String],
    cancel: &tokio_util::sync::CancellationToken,
    sink: &mut dyn UserMessageSink,
    build_output: Option<&mut dyn BuildOutputTarget>,
    definitions: &crate::command::commands::workflow_admission::AdmittedDefinitions,
) -> Result<crate::engine::agent::image_freshness::StaleImageRefresh, CommandError> {
    until_cancelled(
        cancel,
        refresh_stale_images(
            engines,
            session,
            agents,
            cancel,
            sink,
            build_output,
            definitions,
        ),
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn refresh_stale_images(
    engines: &Engines,
    session: &Session,
    agents: &[String],
    cancel: &tokio_util::sync::CancellationToken,
    sink: &mut dyn UserMessageSink,
    build_output: Option<&mut dyn BuildOutputTarget>,
    definitions: &crate::command::commands::workflow_admission::AdmittedDefinitions,
) -> Result<crate::engine::agent::image_freshness::StaleImageRefresh, CommandError> {
    use crate::engine::agent::image_freshness::SessionImageInputs;
    if session.lease_images().is_some()
        || engines.runtime.capabilities().image_acquisition
            != crate::engine::agent_runtime::ImageAcquisition::Build
    {
        return Ok(Default::default());
    }
    // Recipes are provisioned in, hashed from and built from the one root
    // the session's images are built from (`image_setup_root`).
    let inputs = SessionImageInputs::for_session(session)?;
    let recipes = inputs.recipes();
    let project_tag = session.project_image_tag();
    let mut agents = agents.to_vec();
    agents.sort();
    agents.dedup();
    for agent in &agents {
        let name =
            crate::data::session::AgentName::new(agent.as_str()).map_err(EngineError::Data)?;
        let definition = definitions.resolve_for(engines, session, &name).await?;
        let sync =
            crate::engine::agent::provision_agent_dockerfile(&definition, &recipes, &project_tag)
                .await?;
        for warning in sync.warnings {
            sink.write_message(UserMessage {
                level: MessageLevel::Warning,
                text: warning,
            });
        }
    }
    prepare_workflow_images_at(
        engines,
        &inputs,
        &agents,
        crate::engine::agent::image_freshness::MissingImages::Skip,
        cancel,
        sink,
        build_output,
    )
    .await
}

/// Run an image preparation step until `cancel` fires. A fired cancel ends
/// it with [`CommandError::Aborted`] (the token has already stopped its
/// builds), never an image failure; an unfired one changes nothing.
async fn until_cancelled<T>(
    cancel: &tokio_util::sync::CancellationToken,
    work: impl std::future::Future<Output = Result<T, CommandError>>,
) -> Result<T, CommandError> {
    // Image preparation is a deep future; keep it on the heap so the
    // workflow command's own future stays small on the caller's stack.
    let work = Box::pin(work);
    tokio::select! {
        biased;
        _ = cancel.cancelled() => Err(CommandError::Aborted),
        result = work => match result {
            Err(CommandError::Engine(EngineError::ImageAcquisitionCancelled))
                if cancel.is_cancelled() =>
            {
                Err(CommandError::Aborted)
            }
            result => result,
        },
    }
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
    cancel: &tokio_util::sync::CancellationToken,
    sink: &mut dyn UserMessageSink,
    build_output: Option<&mut dyn BuildOutputTarget>,
) -> Result<crate::engine::agent::image_freshness::StaleImageRefresh, CommandError> {
    let mut sink = StepImageSink { sink, build_output };
    Ok(
        crate::engine::agent::image_freshness::prepare_session_images_until(
            engines.runtime.clone(),
            inputs,
            agents,
            missing,
            cancel,
            &mut sink,
        )
        .await?,
    )
}

/// Make `agent`'s image ready for a workflow step through the one engine
/// entry ([`crate::engine::agent::AgentEngine::ensure_agent_image`]): a
/// missing image is built (or imported), an installed one kept, since the
/// caller refreshed the pool's stale images once
/// ([`refresh_stale_workflow_images`]). A missing Dockerfile or a failed
/// build is a hard error and is never routed through the repair loop. On a
/// project-owned setup an image failure is mapped exactly as a launch maps
/// it ([`crate::command::project::agent_launch::image_error`]); a fired
/// `cancel` stops the build and ends with [`CommandError::Aborted`].
#[cfg(test)]
pub(crate) async fn ensure_agent_image(
    engines: &Engines,
    agent: &str,
    session: &crate::data::session::Session,
    cancel: &tokio_util::sync::CancellationToken,
    sink: &mut dyn UserMessageSink,
) -> Result<(), CommandError> {
    ensure_agent_image_with_build_output(
        engines,
        agent,
        session,
        cancel,
        sink,
        None,
        &Default::default(),
    )
    .await
}

/// [`ensure_agent_image`] with the raw build output optionally redirected to a
/// [`BuildOutputTarget`] instead of streaming through `sink`. Lifecycle
/// messages still go to `sink` either way.
pub(crate) async fn ensure_agent_image_with_build_output(
    engines: &Engines,
    agent: &str,
    session: &crate::data::session::Session,
    cancel: &tokio_util::sync::CancellationToken,
    sink: &mut dyn UserMessageSink,
    build_output: Option<&mut dyn BuildOutputTarget>,
    definitions: &crate::command::commands::workflow_admission::AdmittedDefinitions,
) -> Result<(), CommandError> {
    let name = crate::data::session::AgentName::new(agent).map_err(EngineError::Data)?;
    let definition = definitions.resolve_for(engines, session, &name).await?;
    let mut sink = StepImageSink { sink, build_output };
    let ready = async {
        engines
            .agent_engine
            .ensure_agent_image_from(
                session,
                &name,
                Some(&definition),
                crate::engine::agent::ImageReadiness::WorkflowStep,
                cancel,
                &mut sink,
            )
            .await
            .map_err(|error| crate::command::project::agent_launch::image_error(session, error))
    };
    until_cancelled(cancel, ready).await
}

/// Prepare one agent image on an importing runtime from a caller's recipe:
/// the supplied `project_dockerfile` is used, never
/// `runtime.dockerfile` from session configuration, and every stale-image
/// warning the preparer reports is returned so the run records it.
/// `definition` is the agent's, already resolved off the executor.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn import_agent_image_from_recipe(
    engines: &Engines,
    root: &std::path::Path,
    project_dockerfile: &std::path::Path,
    agent: &str,
    definition: crate::engine::agent::ResolvedAgent,
    session: &crate::data::session::Session,
    cancel: &tokio_util::sync::CancellationToken,
    sink: &mut dyn UserMessageSink,
    build_output: Option<&mut dyn BuildOutputTarget>,
) -> Result<Vec<crate::data::execution_event::ImageStaleWarning>, CommandError> {
    use crate::engine::image_prep::{AgentImagePreparer, BuildPolicy};
    // The context's default agent is the session's configured one, not the
    // agent being prepared: a non-default agent must not reuse a
    // single-image default source, exactly as `ready` refuses it.
    let context = crate::engine::image_prep::ImageBuildContext {
        git_root: root.to_path_buf(),
        project_dockerfile: project_dockerfile.to_path_buf(),
        default_agent: session.configured_agent().as_str().to_string(),
    };
    let mut collecting = CollectStale {
        sink,
        warnings: Vec::new(),
    };
    let mut preparer = AgentImagePreparer::new(
        session.effective_config().builtin_settings()?,
        engines.runtime.clone(),
        crate::data::fs::data_paths::data_home(session.effective_config().env())?.into(),
        context,
    )
    .with_definition_env(session.env().clone())
    .with_definition(definition)
    .with_cancel(cancel);
    let tag = if session.project().is_some() {
        // The pinned setup root names the family the launch will ask for; a
        // project-owned folder never takes a repository-style identity.
        preparer = preparer.with_setup_root(session.setup_root());
        session.agent_image_tag(agent)
    } else {
        crate::data::image_tags::agent_image_tag(root, agent)
    };
    let mut step_sink = StepImageSink {
        sink: &mut collecting,
        build_output,
    };
    preparer
        .prepare_for_run(&tag, agent, BuildPolicy::ImportOnly, &mut step_sink)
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

#[cfg(test)]
mod dynamic_flag_tests {
    use super::*;

    fn dynamic_flags(work_item: Option<&str>) -> ExecWorkflowCommandFlags {
        ExecWorkflowCommandFlags {
            prerequisites: Default::default(),
            stored_prerequisite_policy: None,
            overlay_source: crate::data::config::overlays::OverlaySource::Cli,
            workflow: None,
            work_item: work_item.map(str::to_string),
            non_interactive: true,
            plan: false,
            allow_docker: false,
            worktree: true,
            yolo: true,
            yolo_authorized: true,
            auto: false,
            auto_explicit: false,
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
        use crate::command::dispatch::{catalogue::CommandCatalogue, parsed_input};
        use crate::command::instance::feeds::{ContainerSlotEvent, TabCommandFeeds};
        use crate::command::instance::frontend::{DialogChannels, InstanceCommandFrontend};
        use crate::command::launch::launch_facts;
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
            let choice = resolve_leader_model(&flags, &session, &resolved).unwrap();
            let (agent, model) = (choice.agent, choice.model);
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
            crate::command::launch::LaunchReports::report_launch(
                &mut frontend,
                launch_facts(
                    &agent,
                    &crate::engine::agent::AgentRunOptions {
                        model,
                        launch_mode: LaunchMode::Stdio,
                        ..Default::default()
                    },
                    Some(RuntimeKind::Docker),
                    Some("leader".into()),
                ),
            );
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
