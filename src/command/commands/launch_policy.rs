//! Layer 2 — `LaunchPolicy`: the decisions a command makes when it is about
//! to put an agent in front of a user.
//!
//! Which agent runs, whether it runs over ACP or stdio, which context
//! directories it gets, and how the end of the session is reported are all
//! business logic, so they live here rather than beside the Layer 0 overlay
//! grammar they consume (`data::config::overlays`, WI 0114 F-27).
//!
//! Stateless helpers parse command overlay flags and report launch outcomes;
//! session-bound policy resolves agent and transport intent against config.

pub mod agent_session;

use crate::command::context::scope::{RepoContextScope, RepoContextSource};
use crate::command::error::CommandError;
use crate::data::config::agents::LaunchMode;
use crate::data::config::overlays::{
    ContextOverlaySpec, ContextScope, OverlayPermission, TypedOverlay,
};
use crate::data::config::EffectiveConfig;
use crate::data::context::{
    project_context_guidance, secondary_repo_context_guidance, RepoContextIdentities,
};
use crate::data::fs::ContextDirResolver;
use crate::data::message::{MessageLevel, UserMessage, UserMessageSink};
use crate::data::project::{
    secondary_repo_context_guest_path, RepoBindingId, PROJECT_CONTEXT_GUEST_PATH,
};
use crate::data::session::{AgentName, RepoContextBinding, Session};
use crate::data::workspace::WorkspaceAccess;
use crate::engine::agent::definition::SystemPromptMode;
use crate::engine::agent::first_party::{first_party, FIRST_PARTY_AGENTS};
use crate::engine::agent::registry::AgentRegistry;
use crate::engine::agent_runtime::execution::AgentExitInfo;
use crate::engine::context_prompt::{ContextPromptBuilder, WorkflowStepInfo};
use crate::engine::error::EngineError;
use crate::engine::git::GitEngine;
use crate::engine::overlay::ContextOverlay;

/// Resolve the caller's Docker grant before workspace/runtime admission.
pub fn effective_docker_grant(
    session: &crate::data::session::Session,
    overlay_flags: &[String],
) -> Result<bool, CommandError> {
    let overlays = LaunchPolicy::parse_overlay_flags(overlay_flags)?;
    Ok(session
        .collected_overlays(overlays, None, None)?
        .docker
        .effective())
}

pub fn docker_warning(step: Option<&str>) -> UserMessage {
    let text = crate::data::config::overlays::DOCKER_OVERLAY_WARNING;
    UserMessage {
        level: MessageLevel::Warning,
        text: match step {
            Some(step) => format!("workflow step '{step}': {text}"),
            None => text.into(),
        },
    }
}

pub fn report_docker_requests(
    docker: &crate::data::config::overlays::DockerOverlay,
    sink: &mut dyn UserMessageSink,
) {
    if docker.effective() {
        return;
    }
    for source in &docker.requested_by {
        sink.write_message(UserMessage {
                level: MessageLevel::Warning,
                text: format!("docker() in {} does not grant host Docker access; pass --overlay 'docker()' or set it in ~/.awman/config.json", source.label()),
            });
    }
}

/// The container destinations of a launch's directory overlays, which the
/// project mount layout must leave free.
pub fn overlay_guest_paths(
    session: &Session,
    collected: &crate::data::config::overlays::CollectedOverlays,
) -> Result<Vec<std::path::PathBuf>, CommandError> {
    let declarations = session
        .workspace_exclusion_declarations()
        .map_err(crate::data::error::DataError::from)?;
    if declarations.is_empty() {
        return Ok(collected
            .directories
            .iter()
            .map(|d| d.container.clone().into())
            .collect());
    }
    let mounts = if let Some(pin) = session.project() {
        pin.bindings
            .iter()
            .map(|binding| {
                binding
                    .authority
                    .check_workspace(&binding.host_root)
                    .map_err(|e| CommandError::Other(e.to_string()))?;
                Ok(crate::data::workspace::WorkspaceExclusionMount::repository(
                    binding.id,
                    &binding.host_root,
                    crate::data::project::paths::repo_guest_path(&binding.slug),
                    WorkspaceAccess::ReadWrite,
                ))
            })
            .collect::<Result<Vec<_>, CommandError>>()?
    } else {
        vec![
            crate::data::workspace::WorkspaceExclusionMount::default_mount(
                session.git_root(),
                crate::data::workspace::WORKSPACE_GUEST_PATH,
                WorkspaceAccess::ReadWrite,
            ),
        ]
    };
    let resolution = crate::data::workspace::resolve_workspace_exclusions(
        crate::data::workspace::WorkspaceExclusionRequest {
            declarations: &declarations,
            mounts: &mounts,
            overlays: &collected.declarations,
            invoking_cwd: session.working_dir(),
        },
    )
    .map_err(crate::data::error::DataError::from)?;
    let mut directories = collected.directories.clone();
    resolution.retain_surviving(&mut directories, session.working_dir());
    Ok(directories
        .iter()
        .filter(|directory| {
            !resolution.warnings().iter().any(|warning| {
                warning.overlay().guest() == std::path::Path::new(&directory.container)
            })
        })
        .map(|d| std::path::PathBuf::from(&d.container))
        .collect())
}

/// Move collected directory, SSH, skill and env overlays onto a launch's run
/// options. Context overlays are resolved separately
/// ([`LaunchPolicy::resolve_context_overlays`]).
pub fn apply_collected_overlays(
    collected: crate::data::config::overlays::CollectedOverlays,
    run: &mut crate::engine::agent::AgentRunOptions,
) {
    run.overlay_declarations = collected.declarations;
    run.allow_docker = collected.docker.effective();
    run.directory_overlays = collected.directories;
    run.ssh_directories = collected.ssh_directories;
    run.include_all_skills = collected.include_all_skills;
    run.named_skills = collected.named_skills;
    run.env_passthrough =
        (!collected.env_passthrough.is_empty()).then_some(collected.env_passthrough);
}

/// Validate and create one context directory. `false` means it could not be
/// created and was reported; the launch goes on without that mount and its
/// prompt section. An unsafe path is always an error.
fn prepare_context_dir(
    resolver: &ContextDirResolver,
    host_path: &std::path::Path,
    sink: &mut dyn UserMessageSink,
) -> Result<bool, CommandError> {
    crate::data::fs::context_dirs::validate_context_path(resolver.awman_home(), host_path)
        .map_err(context_refused)?;
    if let Err(e) = ContextDirResolver::ensure_exists(host_path) {
        tracing::warn!(%e, "context overlay directory creation failed");
        sink.write_message(UserMessage {
            level: MessageLevel::Warning,
            text: "context overlay: failed to create directory".into(),
        });
        return Ok(false);
    }
    Ok(true)
}

/// A fixed, path-free refusal; the detail goes to the log.
fn context_refused(error: crate::data::error::DataError) -> CommandError {
    tracing::warn!(%error, "context overlay path refused");
    CommandError::Other("context overlay directory is unavailable".into())
}

/// Result of resolving an ACP request for a concrete agent.
///
/// This is deliberately command-layer policy: the engine remains the final
/// safety guard, while this decision determines whether a repository default
/// may use the configured fallback before any setup, overlay, or runtime work.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LaunchModeDecision {
    Stdio,
    Acp,
    StdioWithFallbackWarning,
}

/// The launch-time policy for one session.
///
/// Borrows the session rather than owning it: every caller already holds one,
/// and the policy keeps no state of its own.
pub struct LaunchPolicy<'a> {
    session: &'a Session,
    definition: Option<&'a crate::engine::agent::ResolvedAgent>,
    git: Option<&'a GitEngine>,
    workspace_access: Option<WorkspaceAccess>,
    context_identities: Option<RepoContextIdentities>,
    /// Named projects: the bindings this launch mounts (a per-step `repos`
    /// view). `None` = every binding.
    mounted_bindings: Option<Vec<RepoBindingId>>,
}

impl<'a> LaunchPolicy<'a> {
    pub fn for_session(session: &'a Session) -> Self {
        Self {
            session,
            definition: None,
            git: None,
            workspace_access: None,
            context_identities: None,
            mounted_bindings: None,
        }
    }

    /// Keep context compatibility notices on the admitted definition too.
    pub fn with_definition(mut self, definition: &'a crate::engine::agent::ResolvedAgent) -> Self {
        self.definition = Some(definition);
        self
    }

    /// Supply the git engine `resolve_context_overlays` needs to name the
    /// repository's `context(repo)` directory.
    ///
    /// Layer 0's `ContextDirResolver` no longer shells out to git (WI 0114
    /// F-29), so the `origin` URL is read here and passed down. Without a git
    /// engine the resolver falls back to the `_local/{dirname}` directory —
    /// the same directory a repository with no remote has always used.
    pub fn with_git(mut self, git: &'a GitEngine) -> Self {
        self.git = Some(git);
        self
    }

    /// Declare the launch's effective workspace access: the launch plan's
    /// access, which covers `--read-only-workspace`, `--plan` and their
    /// per-step equivalents.
    ///
    /// A named-project launch must declare it before project or repository
    /// contexts resolve, and a read-only one mounts both read-only. The
    /// Default project ignores it: its contexts keep their own permission.
    pub fn with_workspace_access(mut self, access: WorkspaceAccess) -> Self {
        self.workspace_access = Some(access);
        self
    }

    /// Reuse the repository context identities frozen at admission (retries,
    /// generated steps, recovery) instead of reading Git origins again.
    pub fn with_context_identities(mut self, identities: RepoContextIdentities) -> Self {
        self.context_identities = Some(identities);
        self
    }

    /// Limit `context(repo)` to the bindings this launch mounts: an omitted
    /// secondary gets no `/awman/context/repos/<slug>` and an omitted primary
    /// no `/awman/context/repo`. `context(project)` and `context(global)` are
    /// unaffected.
    pub fn with_mounted_bindings(mut self, bindings: Vec<RepoBindingId>) -> Self {
        self.mounted_bindings = Some(bindings);
        self
    }

    fn binding_mounted(&self, binding: RepoBindingId) -> bool {
        self.mounted_bindings
            .as_ref()
            .is_none_or(|mounted| mounted.contains(&binding))
    }

    /// Refuse context scopes this session cannot provide. Touches nothing on
    /// disk, so preflight calls it on every collected overlay set before images,
    /// worktrees or credentials are prepared; `resolve_context_overlays`
    /// applies it again.
    ///
    /// `context(project)` needs a named project and never falls back to another
    /// scope. A named session without a pinned invocation can resolve neither
    /// project nor repository contexts.
    pub fn require_context_scopes(&self, specs: &[ContextOverlaySpec]) -> Result<(), CommandError> {
        let wants = |scope| specs.iter().any(|spec| spec.scope == scope);
        if self.session.project_membership().is_none() {
            if wants(ContextScope::Project) {
                return Err(CommandError::ProjectContextScope);
            }
        } else if self.session.project().is_none()
            && (wants(ContextScope::Project) || wants(ContextScope::Repo))
        {
            return Err(CommandError::ProjectPlanMissing);
        }
        Ok(())
    }

    /// The repository context identity of every binding of the pinned project,
    /// to be stored in the run snapshot at admission. Session-keyed and staged
    /// contexts are durable already and are not recorded. Creates nothing.
    pub fn resolve_context_identities(&self) -> Result<RepoContextIdentities, CommandError> {
        let pin = self
            .session
            .project()
            .ok_or(CommandError::ProjectPlanMissing)?;
        let resolver = self.context_resolver()?;
        let scope = RepoContextScope::new(&resolver, self.session);
        let mut identities = RepoContextIdentities::default();
        if matches!(self.session.repo_context(), RepoContextBinding::Staged(_)) {
            return Ok(identities);
        }
        for binding in &pin.bindings {
            let dir = if binding.id == pin.primary {
                if !matches!(self.session.repo_context(), RepoContextBinding::Inferred) {
                    continue;
                }
                let remote = self.remote_url(scope.inference_root())?;
                scope.resolve(None, remote.as_deref()).host_dir
            } else {
                let remote = self.remote_url(&binding.host_root)?;
                resolver.repo_dir(remote.as_deref(), &binding.host_root)
            };
            identities
                .insert(&resolver, binding.id, &dir)
                .map_err(context_refused)?;
        }
        Ok(identities)
    }

    fn context_resolver(&self) -> Result<ContextDirResolver, CommandError> {
        ContextDirResolver::from_env(self.session.env()).map_err(|e| {
            tracing::warn!(%e, "context resolver failed");
            CommandError::Other("context directory is unavailable".into())
        })
    }

    /// The frozen directory of `binding`. A frozen set that lacks it is
    /// refused rather than inferred again.
    fn frozen_repo_dir(
        &self,
        resolver: &ContextDirResolver,
        identities: &RepoContextIdentities,
        binding: RepoBindingId,
    ) -> Result<std::path::PathBuf, CommandError> {
        identities
            .dir(resolver, binding)
            .map_err(context_refused)?
            .ok_or_else(|| {
                CommandError::Other(
                    "the admitted run has no repository context identity for a project binding"
                        .into(),
                )
            })
    }

    /// The `origin` URL of the repository at `root`, or `None` when there is
    /// no git engine, no remote, or the remote is configured empty. A failed
    /// Git configuration probe is an error, never absence: reading it as "no
    /// origin" would silently select a different context directory.
    fn remote_url(&self, root: &std::path::Path) -> Result<Option<String>, CommandError> {
        match self.git {
            Some(git) => Ok(git.try_remote_effective_url(root, "origin")?),
            None => Ok(None),
        }
    }

    /// Resolve the agent name to use for a command, in precedence order:
    ///   1. explicit CLI flag (`flag`)
    ///   2. `session.default_agent()` (which itself resolves flag > repo > global)
    ///   3. fallback to `"claude"` so a fresh repo with no config still works.
    ///
    /// Frontends (CLI / TUI / API session-setup) must funnel through this helper
    /// so the agent choice is uniformly driven by `.awman/config.json`, with the
    /// hard-coded fallback only used as a last resort.
    pub fn resolve_agent(&self, flag: &Option<String>) -> Result<AgentName, CommandError> {
        if let Some(name) = flag.as_deref() {
            return AgentName::new(name).map_err(CommandError::from);
        }
        Ok(self.session.configured_agent())
    }

    /// Resolve chat / exec prompt intent against the session's config. A repo
    /// agent paired with repo ACP is explicit only while that agent is selected.
    pub fn single_agent_launch_mode(
        &self,
        agent: &AgentName,
        supports_acp: bool,
        agent_flag: &Option<String>,
        model_flag: &Option<String>,
        launch_mode_flag: Option<LaunchMode>,
    ) -> Result<LaunchModeDecision, EngineError> {
        let current = self.session.effective_config();
        let mut flags = current.flags().clone();
        flags.agent = agent_flag.clone();
        flags.model = model_flag.clone();
        let mut layers = current.layers().clone();
        if let Some(mode) = launch_mode_flag {
            layers.set.0.push((
                "agents.launchMode".into(),
                serde_json::to_value(mode).expect("launch mode serializes"),
            ));
        }
        let config = EffectiveConfig::resolve(layers, flags, current.env().clone())?;
        let repo = current.layers().repo.agents.clone().unwrap_or_default();
        let explicit_acp = launch_mode_flag == Some(LaunchMode::Acp)
            || (agent_flag.is_none()
                && repo.default.is_some()
                && repo.launch_mode == Some(LaunchMode::Acp));
        Self::resolve_launch_mode(&config, agent, supports_acp, explicit_acp)
    }

    /// Parse repeated overlay flags in order, retaining the original flag
    /// value in a structured error. The caller supplies its own error message.
    pub fn parse_overlay_flags(values: &[String]) -> Result<Vec<TypedOverlay>, CommandError> {
        let mut overlays = Vec::new();
        for value in values {
            let parsed = crate::command::commands::parse_overlay_list(value).map_err(|reason| {
                CommandError::InvalidOverlaySpec {
                    spec: value.clone(),
                    reason,
                }
            })?;
            overlays.extend(parsed);
        }
        Ok(overlays)
    }

    /// Apply the ACP support and fallback policy after normal agent resolution.
    /// Explicit single-agent ACP intent is never downgraded.
    pub fn resolve_launch_mode(
        config: &EffectiveConfig,
        agent: &AgentName,
        supports_acp: bool,
        explicit_single_agent_acp: bool,
    ) -> Result<LaunchModeDecision, EngineError> {
        use crate::data::config::agents::AcpFallback;
        use crate::data::config::agents::LaunchMode;

        if config.launch_mode() == LaunchMode::Stdio {
            return Ok(LaunchModeDecision::Stdio);
        }
        if supports_acp {
            return Ok(LaunchModeDecision::Acp);
        }
        if explicit_single_agent_acp || config.acp_fallback() == AcpFallback::Error {
            return Err(EngineError::AcpUnsupported {
                agent: agent.as_str().to_string(),
            });
        }
        Ok(LaunchModeDecision::StdioWithFallbackWarning)
    }

    pub fn acp_fallback_warning(agent: &AgentName) -> String {
        format!(
            "agent '{}' does not support ACP; falling back to stdio for this session (refuse instead with `awman config set agents.acpFallback error`)",
            agent.as_str()
        )
    }

    /// The vendor-deprecation warning for `agent`, or `None` when its vendor
    /// still supports it.
    ///
    /// The note is a per-agent fact and lives in the first-party table
    /// (`AgentDefinition::deprecation_note`, F-32; custom agents carry none).
    /// `chat` and `exec prompt` each carried their own
    /// vendor-specific warning text; they now ask here.
    pub fn deprecation_warning(agent: &AgentName) -> Option<UserMessage> {
        first_party(agent.as_str())?
            .deprecation_note
            .map(|text| UserMessage {
                level: MessageLevel::Warning,
                text,
            })
    }

    /// The per-launch notes a first-party agent declares for this run, in the
    /// order they are shown: the agent's informational `launch_note`
    /// (opencode-v2's isolation note) and, when the run takes the interactive
    /// model fallback, the interface-change warning (opencode-v2 `mini`).
    ///
    /// One helper for every launch path (`chat`, `exec prompt`, workflow
    /// steps, API sessions that go through them) so the same agent shows the
    /// same notes regardless of runtime. Sandbox runtimes receive them through
    /// the same frontend, so nothing is shown twice.
    pub fn launch_notices(
        agent: &AgentName,
        run: &crate::engine::agent::AgentRunOptions,
    ) -> Vec<UserMessage> {
        let Some(def) = first_party(agent.as_str()) else {
            return Vec::new();
        };
        let mut notes = Vec::new();
        if let Some(text) = &def.launch_note {
            notes.push(UserMessage {
                level: MessageLevel::Info,
                text: text.clone(),
            });
        }
        if let Some(text) = def.interactive_model_notice(run) {
            notes.push(UserMessage {
                level: MessageLevel::Warning,
                text: text.to_string(),
            });
        }
        // WI 0070: an inherited environment default that would select an
        // incompatible starting mode is not passed (the host is unchanged).
        for name in crate::engine::agent::plan_env_dropped(&def, run) {
            notes.push(UserMessage {
                level: MessageLevel::Warning,
                text: format!("{name} is not passed to a --plan launch"),
            });
        }
        notes
    }

    /// Resolve `ContextOverlaySpec`s into `ContextOverlay`s (host paths ensured-to-exist)
    /// and build the combined system prompt. Used by `chat`, `exec_prompt`, and
    /// `exec_workflow`.
    ///
    /// `workflow_step_info` is `Some` when running inside a multi-step workflow
    /// (provides step progress for the prompt); `None` for chat / exec_prompt.
    ///
    /// `workflow_invocation_id` keys the workflow context directory. Inside a
    /// workflow, pass `WorkflowState::invocation_id` so resumed runs reuse the same
    /// dir. For `chat`/`exec prompt`, pass `None` and the session UUID is used as
    /// a stable per-session fallback.
    ///
    /// `agent` is used to emit `Warning`/`Info` `UserMessage`s when the agent's
    /// system-prompt delivery is degraded (`Replace`) or unsupported.
    ///
    /// Overlays and prompt sections are ordered global → project → repo →
    /// workflow, and the first spec of a scope selects its permission. In a
    /// named project `context(repo)` mounts the primary repository's context at
    /// `/awman/context/repo` and each other binding's under
    /// `/awman/context/repos/<slug>`; see [`Self::with_workspace_access`].
    pub fn resolve_context_overlays(
        &self,
        specs: &[ContextOverlaySpec],
        agent: &AgentName,
        workflow_invocation_id: Option<uuid::Uuid>,
        workflow_step_info: Option<&WorkflowStepInfo>,
        sink: &mut dyn UserMessageSink,
    ) -> Result<(Vec<ContextOverlay>, Option<String>), CommandError> {
        let mut specs = specs.to_vec();
        if matches!(self.session.repo_context(), RepoContextBinding::Staged(_))
            && !specs.iter().any(|s| s.scope == ContextScope::Repo)
        {
            specs.push(ContextOverlaySpec {
                key: None,
                scope: ContextScope::Repo,
                permission: OverlayPermission::ReadWrite,
            });
        }
        if specs.is_empty() {
            return Ok((vec![], None));
        }
        self.require_context_scopes(&specs)?;
        // A stable sort keeps the first source of each scope in front.
        specs.sort_by_key(|spec| spec.scope.prompt_rank());
        specs.dedup_by_key(|spec| spec.scope);

        let project = self.session.project();
        let read_only_project = match project {
            Some(_)
                if specs.iter().any(|spec| {
                    matches!(spec.scope, ContextScope::Project | ContextScope::Repo)
                }) =>
            {
                // A launch path that has not declared its access could mount
                // project knowledge writable in a read-only run.
                self.workspace_access
                    .ok_or_else(|| {
                        tracing::error!(
                            "named-project context resolution without a declared workspace access"
                        );
                        CommandError::ProjectPlanMissing
                    })?
                    .is_read_only()
            }
            _ => false,
        };

        let resolver = self.context_resolver()?;
        let repo_scope = RepoContextScope::new(&resolver, self.session);

        // Read once, not once per spec: `remote_url` shells out to git.
        // Only a repository context needs it, so a launch without one never
        // fails on an unrelated Git configuration problem.
        let remote_url = if specs.iter().any(|spec| spec.scope == ContextScope::Repo) {
            self.remote_url(repo_scope.inference_root())?
        } else {
            None
        };

        let mut overlays = Vec::new();
        let mut global_mounted = false;
        let mut project_permission = None;
        let mut repo_mounted = false;
        let mut secondary_repos = Vec::new();
        let mut workflow_section = None;
        let mut saw_repo_fallback: Option<std::path::PathBuf> = None;

        for spec in &specs {
            let permission = match spec.scope {
                ContextScope::Project | ContextScope::Repo if read_only_project => {
                    OverlayPermission::ReadOnly
                }
                _ => spec.permission,
            };
            let (host_path, container_path) = match spec.scope {
                ContextScope::Global => {
                    let p = resolver.global_dir();
                    (p, std::path::PathBuf::from("/awman/context/global"))
                }
                ContextScope::Project => {
                    // Only the pinned invocation names the project.
                    let pin = project.ok_or(CommandError::ProjectContextScope)?;
                    (
                        resolver.project_dir(pin.project_id),
                        std::path::PathBuf::from(PROJECT_CONTEXT_GUEST_PATH),
                    )
                }
                ContextScope::Repo => {
                    let resolved = repo_scope.resolve(spec.key.as_ref(), remote_url.as_deref());
                    if let Some(ignored) = resolved.ignored_overlay_key {
                        sink.write_message(UserMessage {
                            level: MessageLevel::Warning,
                            text: format!(
                                "context overlay key {} is overridden by the session binding",
                                ignored.as_str()
                            ),
                        });
                    }
                    let mut p = resolved.host_dir;
                    if let (Some(pin), Some(frozen), RepoContextSource::Inferred { .. }) =
                        (project, &self.context_identities, &resolved.source)
                    {
                        p = self.frozen_repo_dir(&resolver, frozen, pin.primary)?;
                    }
                    // Detect the `_local/...` fallback so we can surface an Info
                    // message naming the resolved dir.
                    if let Some(suffix) = p.iter().rev().nth(1).and_then(|c| c.to_str()) {
                        if suffix == "_local" {
                            saw_repo_fallback = Some(p.clone());
                        }
                    }
                    (p, std::path::PathBuf::from("/awman/context/repo"))
                }
                ContextScope::Workflow => {
                    let uuid =
                        workflow_invocation_id.unwrap_or_else(|| self.session.id().as_uuid());
                    let p = resolver.workflow_dir(uuid);
                    (p, std::path::PathBuf::from("/awman/context/workflow"))
                }
            };

            // A step view that omits the primary mounts no primary store.
            let omitted_primary = spec.scope == ContextScope::Repo
                && project.is_some_and(|pin| !self.binding_mounted(pin.primary));
            if omitted_primary {
                saw_repo_fallback = None;
            }
            if !omitted_primary && prepare_context_dir(&resolver, &host_path, sink)? {
                overlays.push(ContextOverlay {
                    scope: spec.scope,
                    host_path,
                    container_path,
                    permission,
                });
                match spec.scope {
                    ContextScope::Global => global_mounted = true,
                    ContextScope::Project => project_permission = Some(permission),
                    ContextScope::Repo => repo_mounted = true,
                    ContextScope::Workflow => {
                        let builder = ContextPromptBuilder::new();
                        workflow_section = if let Some(info) = workflow_step_info {
                            builder.with_workflow(info).build()
                        } else {
                            sink.write_message(UserMessage {
                                level: MessageLevel::Info,
                                text: "context(workflow) is most useful inside a workflow; \
                                       workflow state will be empty"
                                    .to_string(),
                            });
                            builder.with_workflow_oneshot().build()
                        };
                    }
                }
            }

            // Every other bound repository keeps its own store at its own
            // path. An explicit overlay key names the primary's store only.
            let Some(pin) = project.filter(|_| spec.scope == ContextScope::Repo) else {
                continue;
            };
            if matches!(self.session.repo_context(), RepoContextBinding::Staged(_)) {
                continue;
            }
            for binding in pin
                .bindings
                .iter()
                .filter(|b| b.id != pin.primary && self.binding_mounted(b.id))
            {
                let host_path = match &self.context_identities {
                    Some(frozen) => self.frozen_repo_dir(&resolver, frozen, binding.id)?,
                    None => {
                        let remote = self.remote_url(&binding.host_root)?;
                        resolver.repo_dir(remote.as_deref(), &binding.host_root)
                    }
                };
                if prepare_context_dir(&resolver, &host_path, sink)? {
                    overlays.push(ContextOverlay {
                        scope: ContextScope::Repo,
                        host_path,
                        container_path: secondary_repo_context_guest_path(&binding.slug),
                        permission,
                    });
                    secondary_repos.push((binding.slug.clone(), permission));
                }
            }
            // Two bindings with the same origin (or the same directory name
            // without one) share one repository context store. A step that
            // omits one of them must not reach its knowledge through the
            // other's mount, so the shared store is refused, naming both.
            let same = |a: &std::path::Path, b: &std::path::Path| {
                crate::data::fs::path_guard::canonicalize_lenient(a)
                    == crate::data::fs::path_guard::canonicalize_lenient(b)
            };
            for omitted in pin.bindings.iter().filter(|b| !self.binding_mounted(b.id)) {
                let store = match &self.context_identities {
                    Some(frozen) => self.frozen_repo_dir(&resolver, frozen, omitted.id)?,
                    None => {
                        let remote = self.remote_url(&omitted.host_root)?;
                        resolver.repo_dir(remote.as_deref(), &omitted.host_root)
                    }
                };
                if let Some(shared) = overlays
                    .iter()
                    .filter(|o| o.scope == ContextScope::Repo)
                    .find(|o| same(&o.host_path, &store))
                {
                    let holder =
                        if shared.container_path == std::path::Path::new("/awman/context/repo") {
                            pin.primary_binding().slug.to_string()
                        } else {
                            shared
                                .container_path
                                .file_name()
                                .map(|n| n.to_string_lossy().into_owned())
                                .unwrap_or_default()
                        };
                    return Err(CommandError::Other(format!(
                        "context(repo): repositories `{holder}` and `{}` share one repository \
                         context store (same origin or directory name), and this step omits \
                         `{}`; mount both with `repos`, or give the repositories distinct origins",
                        omitted.slug, omitted.slug
                    )));
                }
            }
        }

        if let Some(path) = saw_repo_fallback {
            tracing::debug!(path = %path.display(), "context repo uses local fallback");
            sink.write_message(UserMessage {
                level: MessageLevel::Info,
                text: "context(repo): no git remote configured; using local fallback at /awman/context/repo".into(),
            });
        }

        // Surface agent-compatibility warnings now that we know context overlays
        // will be active for this run.
        if let Some(def) = self
            .definition
            .cloned()
            .or_else(|| AgentRegistry::resolve_for_session(self.session, agent).ok())
        {
            match &def.system_prompt_delivery {
                SystemPromptMode::Replace => {
                    sink.write_message(UserMessage {
                        level: MessageLevel::Warning,
                        text: format!(
                            "context overlay: '{}' replaces the default system prompt with the \
                             context instructions; a baseline preamble is prepended but you may \
                             see degraded tool-use guidance.",
                            agent.as_str()
                        ),
                    });
                }
                // A custom definition in a named project receives the context
                // guidance with the project context, in front of its first
                // prompt (WI 0142 §3a): there is nothing to warn about.
                SystemPromptMode::Unsupported
                    if def.is_custom() && self.session.project_membership().is_some() => {}
                SystemPromptMode::Unsupported => {
                    sink.write_message(UserMessage {
                        level: MessageLevel::Warning,
                        text: format!(
                            "context() overlay mounted for '{}' but system prompt injection is \
                             not supported for this agent; the agent will not be automatically \
                             notified about the context directory.",
                            agent.as_str()
                        ),
                    });
                }
                _ => {}
            }
        }

        // global → project → repo (with the secondary map) → workflow.
        let mut sections = Vec::new();
        if global_mounted {
            sections.extend(ContextPromptBuilder::new().with_global().build());
        }
        if let Some(permission) = project_permission {
            sections.push(project_context_guidance(permission, repo_mounted));
        }
        let repo_section: Vec<String> = repo_mounted
            .then(|| ContextPromptBuilder::new().with_repo().build())
            .flatten()
            .into_iter()
            .chain(
                (!secondary_repos.is_empty())
                    .then(|| secondary_repo_context_guidance(&secondary_repos)),
            )
            .collect();
        if !repo_section.is_empty() {
            sections.push(repo_section.join("\n\n"));
        }
        sections.extend(workflow_section);
        let prompt = (!sections.is_empty()).then(|| sections.join("\n---\n"));
        Ok((overlays, prompt))
    }

    /// Emit launch-time configuration warnings: `agents.flags` entries awman
    /// already manages.
    pub fn warn_config(&self, sink: &mut dyn UserMessageSink) {
        let ec = self.session.effective_config();
        self.warn_redundant_agent_flags(&ec, sink);
    }

    /// Warn once per agent and flag when the configured `agents.flags.<agent>`
    /// list names a flag awman already passes on that agent's interactive
    /// launches (codex `--no-daemon`). The engine drops the duplicate on
    /// those launches; a headless launch keeps it as configured, and the
    /// agent may reject it there (`codex exec` refuses `--no-daemon`).
    fn warn_redundant_agent_flags(&self, ec: &EffectiveConfig, sink: &mut dyn UserMessageSink) {
        for agent in FIRST_PARTY_AGENTS {
            let Some(def) = first_party(agent) else {
                continue;
            };
            let configured = ec.agent_flags(agent);
            for flag in &def.interactive_only_flags {
                if configured.iter().any(|c| c == flag) {
                    sink.write_message(UserMessage {
                        level: MessageLevel::Warning,
                        text: redundant_agent_flag_warning(agent, flag),
                    });
                }
            }
        }
    }

    /// Report the end of an interactive agent session on the sink, reflecting
    /// how it actually ended: Info for a clean exit, Error with the exit code
    /// when the agent exited non-zero, Error when waiting on the agent itself
    /// failed. Shared by `chat` and `exec prompt` so a failed launch is never
    /// reported as a quiet "Agent session ended".
    pub fn report_session_end(
        sink: &mut dyn UserMessageSink,
        command: &str,
        exit: &Result<AgentExitInfo, EngineError>,
    ) {
        let (level, text) = match exit {
            Ok(info) if info.exit_code == 0 => {
                (MessageLevel::Info, "Agent session ended".to_string())
            }
            Ok(info) => (
                MessageLevel::Error,
                format!("Agent session ended with exit code {}", info.exit_code),
            ),
            Err(e) => (
                MessageLevel::Error,
                format!("{command}: failed to wait for agent exit: {e}"),
            ),
        };
        sink.write_message(UserMessage { level, text });
    }
}

// ─── Native start mode and workspace access (WI 0070) ──────────────────────

/// One awman permission-mode flag as the command received it.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ModeRequest {
    /// The flag's resolved value (explicit, or a frontend/profile default).
    pub value: bool,
    /// The caller supplied it themselves.
    pub explicit: bool,
}

impl ModeRequest {
    /// Read `--<flag>` from the catalogue-resolved input: its value and
    /// whether the caller supplied it (a default never authorizes).
    pub fn from_flags(ctx: &crate::command::dispatch::BuildContext, flag: &str) -> Self {
        Self {
            value: ctx.flags.bool(flag),
            explicit: ctx.flags.explicit(flag),
        }
    }
}

/// Everything one launch asks for that `resolve_agent_policy` decides.
#[derive(Debug, Clone, Copy)]
pub struct AgentPolicyRequest<'r> {
    pub agent: &'r AgentName,
    pub plan: bool,
    pub yolo: ModeRequest,
    pub auto: ModeRequest,
    /// The access the mount-access step admitted
    /// (`workspace_access::admit_workspace_access`); reported unchanged.
    pub workspace_access: crate::data::workspace::WorkspaceAccess,
    pub launch: LaunchModeDecision,
    /// Route facts for the native plan probe.
    pub non_interactive: bool,
    pub model_requested: bool,
    /// `docker()`: judged against the runtime by the capability
    /// validator.
    pub allow_docker: bool,
}

/// The one resolution of a launch's native mode, mount access and transport.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentPolicyOutcome {
    /// Reported verbatim (`flags_applied`, results, messages).
    pub policy: crate::data::agent_policy::ResolvedAgentPolicy,
    /// Effective `--yolo` / `--auto` after an inherited default was
    /// suppressed by `--plan`.
    pub yolo: bool,
    pub auto: bool,
    /// The ACP session mode to select and confirm before the first prompt.
    pub acp_mode_id: Option<String>,
    pub notices: Vec<UserMessage>,
}

impl AgentPolicyOutcome {
    /// Set the effective `--yolo` / `--auto` on a launch's run options.
    pub fn apply_modes(&self, run: &mut crate::engine::agent::AgentRunOptions) {
        run.yolo = self
            .yolo
            .then_some(crate::engine::container::options::YoloMode::Enabled);
        run.auto = self
            .auto
            .then_some(crate::engine::container::options::AutoMode::Enabled);
    }
}

/// The plain facts the pure resolver needs: no session, no runtime.
#[derive(Debug, Clone)]
pub(crate) struct PureRequest<'r> {
    pub agent: &'r str,
    pub plan: bool,
    pub yolo: ModeRequest,
    pub auto: ModeRequest,
    pub workspace_access: crate::data::workspace::WorkspaceAccess,
    pub plan_kind: Option<crate::data::agent_policy::NativePlanKind>,
    pub launch: LaunchModeDecision,
    /// Why the agent cannot deliver yolo / auto (it has no flags for it), or
    /// `None` when it can. An explicit request it cannot deliver is refused.
    pub yolo_gap: Option<String>,
    pub auto_gap: Option<String>,
    /// A strict-mode agent: an implied yolo never authorizes it.
    pub strict: bool,
}

/// The warning for a defaulted mode the agent has no flags for.
pub(crate) fn default_mode_not_applied(mode: &str, agent: &str) -> String {
    format!(
        "the default --{mode} is not applied: agent '{agent}' has no equivalent, so it runs \
         with its own default approvals"
    )
}

/// The pure core of [`LaunchPolicy::resolve_agent_policy`]. The mount access
/// arrives decided (`workspace_access::admit_workspace_access`) and the
/// native-mode half never reads it: `--plan` adds no mount restriction and
/// `--read-only-workspace` selects no native mode.
pub(crate) fn resolve_agent_policy_pure(
    req: &PureRequest<'_>,
) -> Result<AgentPolicyOutcome, CommandError> {
    use crate::data::agent_policy::{NativeStartMode, ResolvedAgentPolicy};

    // ── native mode half ──
    for (name, mode) in [("yolo", req.yolo), ("auto", req.auto)] {
        if req.plan && mode.value && mode.explicit {
            return Err(CommandError::MutuallyExclusive {
                command: Vec::new(),
                a: "plan".into(),
                b: name.into(),
            });
        }
    }
    let mut notices = Vec::new();
    let (yolo, auto) = if req.plan {
        for (name, mode) in [("yolo", req.yolo), ("auto", req.auto)] {
            if mode.value {
                notices.push(UserMessage {
                    level: MessageLevel::Info,
                    text: format!(
                        "--plan: the inherited --{name} default is not applied to '{}'",
                        req.agent
                    ),
                });
            }
        }
        (false, false)
    } else {
        (req.yolo.value, req.auto.value)
    };
    // A mode the agent has no flags for: an explicit request is refused; a
    // defaulted one is not in effect, so nothing downstream (argv, ACP
    // permissions, reports) acts on it. Yolo wins over auto, so auto is only
    // judged once yolo is settled.
    let undeliverable = |name: &'static str,
                         mode: ModeRequest,
                         gap: Option<&str>,
                         notices: &mut Vec<UserMessage>|
     -> Result<bool, CommandError> {
        let Some(reason) = gap else { return Ok(true) };
        if mode.explicit {
            return Err(CommandError::from(EngineError::AgentModeUnsupported {
                agent: req.agent.to_string(),
                mode: name,
                reason: reason.to_string(),
            }));
        }
        notices.push(UserMessage {
            level: MessageLevel::Warning,
            text: default_mode_not_applied(name, req.agent),
        });
        Ok(false)
    };
    let yolo = yolo && undeliverable("yolo", req.yolo, req.yolo_gap.as_deref(), &mut notices)?;
    let auto =
        auto && (yolo || undeliverable("auto", req.auto, req.auto_gap.as_deref(), &mut notices)?);
    if yolo && req.strict && !req.yolo.explicit {
        return Err(CommandError::from(EngineError::AgentModeUnsupported {
            agent: req.agent.to_string(),
            mode: "yolo",
            reason: format!(
                "agent '{}' requires an explicit --yolo: implied yolo defaults (API and worker \
                 runs, --dynamic, squad) do not authorize its broad approval mode",
                req.agent
            ),
        }));
    }
    let native_start_mode = if !req.plan {
        NativeStartMode::Default
    } else {
        match req.plan_kind {
            Some(kind) => kind.into(),
            None => {
                return Err(CommandError::from(EngineError::PlanModeUnsupported {
                    agent: req.agent.to_string(),
                }))
            }
        }
    };

    // ── transport ──
    let launch_mode = if req.launch == LaunchModeDecision::Acp {
        LaunchMode::Acp
    } else {
        LaunchMode::Stdio
    };
    Ok(AgentPolicyOutcome {
        policy: ResolvedAgentPolicy {
            native_start_mode,
            workspace_access: req.workspace_access,
            launch_mode,
        },
        yolo,
        auto,
        acp_mode_id: None,
        notices,
    })
}

/// The facts [`AgentDefinition::validate_capabilities`] judges for one
/// admitted policy: the effective modes the outcome decided, the transport,
/// the requested model, and the engine's runtime and access.
///
/// [`AgentDefinition::validate_capabilities`]: crate::engine::agent::definition::AgentDefinition::validate_capabilities
pub(crate) fn launch_capabilities(
    req: &AgentPolicyRequest<'_>,
    outcome: &AgentPolicyOutcome,
    engine: &crate::engine::agent::AgentEngine,
) -> crate::engine::agent::definition::LaunchCapabilities {
    use crate::engine::agent::definition::RunParadigm;
    let runtime = engine.runtime();
    let caps = runtime.capabilities();
    crate::engine::agent::definition::LaunchCapabilities {
        paradigm: if caps.kit_declarative {
            RunParadigm::Sandbox
        } else {
            RunParadigm::Container
        },
        runtime: runtime.display_name(),
        read_only_supported: caps.read_only_workspace(),
        launch_mode: outcome.policy.launch_mode,
        non_interactive: req.non_interactive,
        model_requested: req.model_requested,
        // Configured agent flags are folded in by the option builder; the
        // runtime boundary judges them.
        agent_flags: false,
        plan: req.plan,
        yolo: outcome.yolo,
        auto: outcome.auto,
        yolo_authorized: req.yolo.explicit,
        allow_docker: req.allow_docker,
        workspace_access: outcome.policy.workspace_access,
    }
}

impl LaunchPolicy<'_> {
    /// The only place a launch's native start mode, workspace mount access
    /// and transport are decided (WI 0070). Runs before image preparation,
    /// credentials or mounts. A route that cannot deliver a requested
    /// `--plan` (headless/interactive/ACP/sandbox kit) fails here too, by the
    /// same Layer 1 rule `validate_run` applies again at launch.
    pub fn resolve_agent_policy(
        &self,
        req: AgentPolicyRequest<'_>,
        engine: &crate::engine::agent::AgentEngine,
    ) -> Result<AgentPolicyOutcome, CommandError> {
        let resolved = engine.resolve_definition(self.session, req.agent)?;
        Self::resolve_agent_policy_for(req, &resolved, engine)
    }
    /// [`Self::resolve_agent_policy`] for a caller that already resolved the
    /// agent's definition (`AgentEngine::resolve_definition`).
    ///
    /// After the policy is decided, the effective transport, modes, model,
    /// runtime and access go through the one pure capability validator
    /// ([`AgentDefinition::validate_capabilities`]), so every admission
    /// (`chat`, `exec prompt`, workflow agents, audits, authoring) refuses
    /// what the runtime boundary would refuse, before anything is prepared.
    ///
    /// [`AgentDefinition::validate_capabilities`]: crate::engine::agent::definition::AgentDefinition::validate_capabilities
    pub(crate) fn resolve_agent_policy_for(
        req: AgentPolicyRequest<'_>,
        resolved: &crate::engine::agent::registry::ResolvedAgent,
        engine: &crate::engine::agent::AgentEngine,
    ) -> Result<AgentPolicyOutcome, CommandError> {
        let mut outcome = resolve_agent_policy_pure(&PureRequest {
            agent: req.agent.as_str(),
            plan: req.plan,
            yolo: req.yolo,
            auto: req.auto,
            workspace_access: req.workspace_access,
            plan_kind: req
                .plan
                .then(|| resolved.native_plan.as_ref().map(|p| p.kind))
                .flatten(),
            launch: req.launch,
            yolo_gap: resolved.mode_gap(crate::engine::agent::PermissionMode::Yolo),
            auto_gap: resolved.mode_gap(crate::engine::agent::PermissionMode::Auto),
            strict: resolved.strict_modes,
        })?;
        let capabilities = launch_capabilities(&req, &outcome, engine);
        resolved.validate_capabilities(&capabilities)?;
        if req.plan {
            let probe = crate::engine::agent::AgentRunOptions {
                plan: Some(crate::engine::container::options::PlanMode::Enabled),
                non_interactive: req.non_interactive,
                model: req.model_requested.then(String::new),
                launch_mode: outcome.policy.launch_mode,
                ..Default::default()
            };
            outcome.acp_mode_id = resolved
                .native_plan_delivery(&probe, capabilities.paradigm)?
                .and_then(|delivery| delivery.acp_mode_id);
        }
        Ok(outcome)
    }

    /// The `Info` line a launch that requested a native mode shows, or
    /// `None` for the default mode.
    pub fn native_mode_message(
        agent: &AgentName,
        policy: &crate::data::agent_policy::ResolvedAgentPolicy,
        step: Option<&str>,
    ) -> Option<UserMessage> {
        use crate::data::agent_policy::NativeStartMode;
        let mode = match policy.native_start_mode {
            NativeStartMode::Default => return None,
            NativeStartMode::Plan => "plan",
            NativeStartMode::ReadOnly => "read-only",
            NativeStartMode::Custom => "custom",
        };
        let prefix = step
            .map(|name| format!("Step '{name}': starting"))
            .unwrap_or_else(|| "Starting".into());
        let tail = if policy.workspace_access.is_read_only() {
            ""
        } else {
            "; workspace mounts unchanged"
        };
        Some(UserMessage {
            level: MessageLevel::Info,
            text: format!("{prefix} {} in native {mode} mode{tail}.", agent.as_str()),
        })
    }
}

/// The warning for a configured `agents.flags.<agent>` entry awman already
/// passes on interactive launches. Such a value starts with `-`, which
/// `config set` cannot write, so the fix names the file to edit through
/// `awman config get`.
fn redundant_agent_flag_warning(agent: &str, flag: &str) -> String {
    format!(
        "agents.flags.{agent} includes `{flag}`, which awman already passes on interactive \
         {agent} launches; it is not added twice there, and headless runs may reject it. \
         Remove `{flag}` from agents.flags.{agent} in the config file \
         `awman config get agents.flags.{agent}` names."
    )
}

#[cfg(test)]
mod agent_policy_tests {
    //! WI 0070: the pure resolver over all four flag combinations, agents
    //! with and without a native plan, runtimes with and without read-only
    //! mounts. The two halves never read each other's inputs.
    use super::*;
    use crate::data::agent_policy::{NativePlanKind, NativeStartMode};
    use crate::data::workspace::WorkspaceAccess::{ReadOnly, ReadWrite};

    fn req(plan: bool, read_only: bool) -> PureRequest<'static> {
        PureRequest {
            agent: "agent",
            plan,
            yolo: ModeRequest::default(),
            auto: ModeRequest::default(),
            workspace_access: crate::data::workspace::WorkspaceAccess::from_read_only(read_only),
            plan_kind: Some(NativePlanKind::Plan),
            launch: LaunchModeDecision::Stdio,
            yolo_gap: None,
            auto_gap: None,
            strict: false,
        }
    }

    #[test]
    fn a_redundant_agent_flag_warning_names_the_current_key_and_a_full_command() {
        let text = redundant_agent_flag_warning("codex", "--no-daemon");
        assert!(text.starts_with("agents.flags.codex includes `--no-daemon`"));
        assert!(
            text.contains("`awman config get agents.flags.codex`"),
            "{text}"
        );
        assert!(!text.contains("agentFlags"), "{text}");
    }

    #[test]
    fn an_explicit_mode_the_agent_cannot_deliver_is_refused_and_a_default_is_not() {
        let gap = Some("agent 'agent' has no equivalent of --yolo".to_string());
        let mut explicit = req(false, false);
        explicit.yolo = ModeRequest {
            value: true,
            explicit: true,
        };
        explicit.yolo_gap = gap.clone();
        let error = resolve_agent_policy_pure(&explicit)
            .unwrap_err()
            .to_string();
        assert!(error.contains("no equivalent of --yolo"), "{error}");
        let mut default = req(false, false);
        default.yolo = ModeRequest {
            value: true,
            explicit: false,
        };
        default.yolo_gap = gap;
        // Not in effect: nothing downstream (argv, ACP permissions, reports)
        // may act on it, and the resolver says so.
        let outcome = resolve_agent_policy_pure(&default).unwrap();
        assert!(!outcome.yolo);
        assert!(outcome
            .notices
            .iter()
            .any(|n| n.text.contains("is not applied")));
        // A deliverable auto then applies on its own.
        let mut fallback = req(false, false);
        fallback.yolo = default.yolo;
        fallback.yolo_gap = Some("no yolo".into());
        fallback.auto = ModeRequest {
            value: true,
            explicit: false,
        };
        assert!(resolve_agent_policy_pure(&fallback).unwrap().auto);
        // A strict agent refuses an implied yolo at admission.
        let mut strict = req(false, false);
        strict.yolo = default.yolo;
        strict.strict = true;
        assert!(resolve_agent_policy_pure(&strict)
            .unwrap_err()
            .to_string()
            .contains("requires an explicit --yolo"));
        // Yolo wins over auto: an undeliverable auto beside a yolo is moot.
        let mut both = req(false, false);
        both.yolo = ModeRequest {
            value: true,
            explicit: true,
        };
        both.auto = ModeRequest {
            value: true,
            explicit: true,
        };
        both.auto_gap = Some("no auto".into());
        resolve_agent_policy_pure(&both).unwrap();
    }

    #[test]
    fn the_four_combinations_resolve_independently() {
        for (plan, read_only, mode, access) in [
            (false, false, NativeStartMode::Default, ReadWrite),
            (true, false, NativeStartMode::Plan, ReadWrite),
            (false, true, NativeStartMode::Default, ReadOnly),
            (true, true, NativeStartMode::Plan, ReadOnly),
        ] {
            let out = resolve_agent_policy_pure(&req(plan, read_only)).unwrap();
            assert_eq!(
                out.policy.native_start_mode, mode,
                "plan={plan} ro={read_only}"
            );
            assert_eq!(
                out.policy.workspace_access, access,
                "plan={plan} ro={read_only}"
            );
            assert_eq!(out.policy.launch_mode, LaunchMode::Stdio);
        }
    }

    #[test]
    fn a_missing_native_plan_refuses_only_plan() {
        let mut no_plan = req(true, false);
        no_plan.plan_kind = None;
        let err = resolve_agent_policy_pure(&no_plan).unwrap_err();
        assert_eq!(
            err.code(),
            crate::data::agent_failure::NATIVE_CAPABILITY_UNAVAILABLE
        );
        assert_eq!(err.http_status(), 409);
        // Mount-only never needs a plan kind.
        let mut mount_only = req(false, true);
        mount_only.plan_kind = None;
        let out = resolve_agent_policy_pure(&mount_only).unwrap();
        assert_eq!(out.policy.native_start_mode, NativeStartMode::Default);
        assert_eq!(out.policy.workspace_access, ReadOnly);
    }

    #[test]
    fn explicit_yolo_or_auto_with_plan_is_refused_and_inherited_ones_are_suppressed() {
        for name in ["yolo", "auto"] {
            let explicit = ModeRequest {
                value: true,
                explicit: true,
            };
            let inherited = ModeRequest {
                value: true,
                explicit: false,
            };
            let mut r = req(true, false);
            if name == "yolo" {
                r.yolo = explicit
            } else {
                r.auto = explicit
            }
            let err = resolve_agent_policy_pure(&r).unwrap_err();
            assert_eq!(err.exit_code(), 2, "{name}");
            assert!(
                matches!(err, CommandError::MutuallyExclusive { .. }),
                "{name}"
            );

            let mut r = req(true, false);
            if name == "yolo" {
                r.yolo = inherited
            } else {
                r.auto = inherited
            }
            let out = resolve_agent_policy_pure(&r).unwrap();
            assert!(!out.yolo && !out.auto, "{name} suppressed");
            assert_eq!(out.notices.len(), 1);
            assert!(out.notices[0].text.contains(&format!("--{name}")));

            // Without --plan nothing is suppressed.
            let mut r = req(false, false);
            if name == "yolo" {
                r.yolo = inherited
            } else {
                r.auto = inherited
            }
            let out = resolve_agent_policy_pure(&r).unwrap();
            assert_eq!((out.yolo, out.auto), (name == "yolo", name == "auto"));
            assert!(out.notices.is_empty());
        }
    }

    #[test]
    fn the_transport_follows_the_launch_decision_and_kinds_map_to_start_modes() {
        let mut acp = req(false, false);
        acp.launch = LaunchModeDecision::Acp;
        assert_eq!(
            resolve_agent_policy_pure(&acp).unwrap().policy.launch_mode,
            LaunchMode::Acp
        );
        let mut fallback = req(false, false);
        fallback.launch = LaunchModeDecision::StdioWithFallbackWarning;
        assert_eq!(
            resolve_agent_policy_pure(&fallback)
                .unwrap()
                .policy
                .launch_mode,
            LaunchMode::Stdio
        );
        for kind in NativePlanKind::ALL {
            let mut r = req(true, false);
            r.plan_kind = Some(kind);
            assert_eq!(
                resolve_agent_policy_pure(&r)
                    .unwrap()
                    .policy
                    .native_start_mode,
                NativeStartMode::from(kind)
            );
        }
    }

    #[test]
    fn the_native_mode_message_says_whether_mounts_changed() {
        let agent = AgentName::new("codex").unwrap();
        let mut policy = crate::data::agent_policy::ResolvedAgentPolicy {
            native_start_mode: NativeStartMode::ReadOnly,
            ..Default::default()
        };
        assert_eq!(
            LaunchPolicy::native_mode_message(&agent, &policy, None)
                .unwrap()
                .text,
            "Starting codex in native read-only mode; workspace mounts unchanged."
        );
        policy.workspace_access = ReadOnly;
        assert_eq!(
            LaunchPolicy::native_mode_message(&agent, &policy, Some("plan"))
                .unwrap()
                .text,
            "Step 'plan': starting codex in native read-only mode."
        );
        policy.native_start_mode = NativeStartMode::Default;
        assert!(LaunchPolicy::native_mode_message(&agent, &policy, None).is_none());
    }
}

pub mod settings_profile;

#[cfg(test)]
mod docker_warning_tests {
    #[test]
    fn warning_is_a_warning_and_carries_the_required_text() {
        let warning = super::docker_warning(Some("build"));
        assert!(matches!(
            warning.level,
            crate::data::message::MessageLevel::Warning
        ));
        assert_eq!(
            warning.text,
            format!(
                "workflow step 'build': {}",
                crate::data::config::overlays::DOCKER_OVERLAY_WARNING
            )
        );
    }
}
