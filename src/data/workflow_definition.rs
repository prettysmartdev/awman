//! Workflow file definitions and parsing — Layer 0.
//!
//! Defines the canonical `Workflow` and `WorkflowStep` data types and supports
//! parsing from TOML and YAML files. Parsing produces serializable
//! data only — no engine logic, no DAG validation (see `workflow_dag.rs`),
//! no execution state (see `workflow_state.rs`).

use std::collections::HashMap;
use std::path::Path;

use serde::{Deserialize, Serialize};

use crate::data::error::DataError;

/// Configuration for automatic remediation when a step fails.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemediationConfig {
    pub prompt: String,
    #[serde(default)]
    pub agent: Option<String>,
    #[serde(default)]
    pub model: Option<String>,
    pub max_attempts: u32,
}

/// One agent a workflow launches ([`Workflow::launched_agents`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AgentSource<'a> {
    /// A main-phase step.
    Step(&'a WorkflowStep),
    /// A setup or teardown entry's `on_failure` agent.
    Remediation(&'a RemediationConfig),
}

/// An agent a workflow launches, with what names it in a refusal
/// (`workflow step 'x'`) and where it was declared.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LaunchedAgent<'a> {
    pub label: String,
    pub agent: &'a str,
    pub source: AgentSource<'a>,
}

impl LaunchedAgent<'_> {
    /// The model the agent's own declaration asks for.
    pub fn model(&self) -> Option<&str> {
        match self.source {
            AgentSource::Step(step) => step.model.as_deref(),
            AgentSource::Remediation(remediation) => remediation.model.as_deref(),
        }
    }
}

/// A `repo`/`repos` selector refused by [`Workflow::validate_repo_selectors`]:
/// where it was declared (`workflow step 'x'`, `setup step 0`) and why.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{location}: {reason}")]
pub struct RepoScopeError {
    pub location: String,
    pub reason: String,
}

/// Supported workflow file formats, detected by file extension.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WorkflowFormat {
    Toml,
    Yaml,
}

/// Detect the workflow format from a file extension. `.md` files return
/// `MarkdownNoLongerSupported`; `.json` is explicitly rejected.
pub fn detect_format(path: &Path) -> Result<WorkflowFormat, DataError> {
    match path.extension().and_then(|e| e.to_str()) {
        Some("md") => Err(DataError::MarkdownNoLongerSupported {
            path: path.to_path_buf(),
        }),
        Some("toml") => Ok(WorkflowFormat::Toml),
        Some("yml") | Some("yaml") => Ok(WorkflowFormat::Yaml),
        Some(other) => Err(DataError::WorkflowState(format!(
            "unsupported workflow format '.{other}': expected .toml, .yml, or .yaml"
        ))),
        None => Err(DataError::WorkflowState(
            "workflow file has no extension; expected .toml, .yml, or .yaml".into(),
        )),
    }
}

/// A single step in a multi-agent workflow.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkflowStep {
    #[serde(default)]
    pub settings_profile: Option<crate::data::settings_profile::SettingsProfileName>,
    pub name: String,
    #[serde(default)]
    pub depends_on: Vec<String>,
    pub prompt_template: String,
    #[serde(default)]
    pub agent: Option<String>,
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default)]
    pub overlays: Option<Vec<String>>,
    #[serde(default)]
    pub abort_on_failure: bool,
    /// Mount the workspace read-only for this agent step (`read_only_workspace
    /// = true`). Absent means `false`, so existing workflow files are
    /// unchanged. The command-level `--read-only-workspace` can only add to
    /// this, never clear it (see [`WorkflowStep::workspace_access`]).
    #[serde(default)]
    pub read_only_workspace: bool,
    /// Named projects only: the bound repository slug this step starts in
    /// and whose Git checkout its actions target (`/workspace/repos/<slug>`).
    /// Absent = the project's primary. Not an access restriction: see `repos`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repo: Option<String>,
    /// Named projects only: the bound repository slugs mounted for this step.
    /// Absent = every bound repository. The working-directory repository
    /// (`repo`, or the primary) must be listed. Skipped when absent so the
    /// state hash of a workflow that does not use it is unchanged.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repos: Option<Vec<String>>,
}

impl WorkflowStep {
    /// The workspace access this step runs with, given the command-level
    /// request. Read-only from either source wins.
    pub fn workspace_access(
        &self,
        command: crate::data::workspace::WorkspaceAccess,
    ) -> crate::data::workspace::WorkspaceAccess {
        crate::data::workspace::WorkspaceAccess::from_read_only(self.read_only_workspace)
            .strictest(command)
    }
}

/// How a `clone_repo` setup step handles a target directory that already
/// holds a clone of the requested URL.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CloneConflictMode {
    /// Leave the existing clone in place and succeed (default).
    #[default]
    Skip,
    /// Delete the existing clone and clone a fresh copy.
    Replace,
    /// Fail the step.
    Error,
}

/// A setup phase step — executed before the main workflow steps.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum SetupStep {
    CloneRepo {
        url: String,
        #[serde(default)]
        branch: Option<String>,
        #[serde(default)]
        into: Option<String>,
        #[serde(default)]
        conflict_mode: CloneConflictMode,
    },
    CheckoutCreateBranch {
        branch: String,
        #[serde(default)]
        base: Option<String>,
    },
    PullBranch {
        #[serde(default)]
        remote: Option<String>,
        #[serde(default)]
        branch: Option<String>,
    },
    RunShell {
        command: String,
        #[serde(default)]
        env: Option<HashMap<String, String>>,
    },
    RunScript {
        path: String,
        #[serde(default)]
        env: Option<HashMap<String, String>>,
    },
    PollCi {
        #[serde(default)]
        interval_secs: Option<u32>,
        #[serde(default)]
        max_retries: Option<u32>,
    },
}

/// A teardown phase step — executed after the main workflow steps.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum TeardownStep {
    RunShell {
        command: String,
        #[serde(default)]
        env: Option<HashMap<String, String>>,
    },
    RunScript {
        path: String,
    },
    CommitChanges {
        message: String,
        /// Stage changes according to Git's ignore rules before committing.
        /// Defaults to `true` so a teardown never leaves the agent's work out.
        #[serde(default = "default_add_all")]
        add_all: bool,
    },
    CreatePullRequest {
        #[serde(default)]
        title: Option<String>,
        #[serde(default)]
        body: Option<String>,
        #[serde(default)]
        base: Option<String>,
    },
    PushBranch {
        #[serde(default)]
        remote: Option<String>,
        #[serde(default)]
        branch: Option<String>,
    },
    PollCi {
        #[serde(default)]
        interval_secs: Option<u32>,
        #[serde(default)]
        max_retries: Option<u32>,
    },
}

fn default_add_all() -> bool {
    true
}

/// A setup step entry with optional per-step overlays.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SetupStepEntry {
    #[serde(default)]
    pub overlays: Option<Vec<String>>,
    /// Named projects only: the bound repository slug whose checkout is this
    /// entry's container working directory. Absent = the primary.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repo: Option<String>,
    /// Named projects only: the bound repository slugs mounted for this
    /// entry's container and its `on_failure` agent. Absent = all.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repos: Option<Vec<String>>,
    #[serde(default)]
    pub abort_on_failure: bool,
    #[serde(default)]
    pub on_failure: Option<RemediationConfig>,
    #[serde(flatten)]
    pub step: SetupStep,
}

/// A teardown step entry with optional per-step overlays.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TeardownStepEntry {
    /// A request to ask the owner for this binding's credential; never authority.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub publication: Option<crate::data::project::publication::PublicationRequest>,
    #[serde(default)]
    pub overlays: Option<Vec<String>>,
    /// Named projects only: the bound repository slug whose checkout is this
    /// entry's container working directory. Absent = the primary.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repo: Option<String>,
    /// Named projects only: the bound repository slugs mounted for this
    /// entry's container and its `on_failure` agent. Absent = all.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repos: Option<Vec<String>>,
    #[serde(default)]
    pub abort_on_failure: bool,
    #[serde(default)]
    pub on_failure: Option<RemediationConfig>,
    #[serde(flatten)]
    pub step: TeardownStep,
}

/// One entry's repository scope, for selector validation and launch views.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RepoScopeRef<'a> {
    /// `step '<name>'`, `setup step <i>` or `teardown step <i>`.
    pub location: String,
    /// The working-directory repository; `None` = the primary.
    pub repo: Option<&'a str>,
    /// The mounted repositories; `None` = all.
    pub repos: Option<&'a [String]>,
}

/// Parsed, validated workflow definition. The DAG (`workflow_dag.rs`) and
/// runtime state (`workflow_state.rs`) live in separate modules.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Workflow {
    pub title: Option<String>,
    pub steps: Vec<WorkflowStep>,
    /// Optional workflow-level default agent (overridden by step-level `agent`).
    #[serde(default)]
    pub agent: Option<String>,
    /// Optional workflow-level default model (overridden by step-level `model`).
    #[serde(default)]
    pub model: Option<String>,
    /// Overlays applied to every agent step in this workflow.
    #[serde(default)]
    pub overlays: Option<Vec<String>>,
    /// Setup steps run before the first workflow step.
    #[serde(default)]
    pub setup: Vec<SetupStepEntry>,
    /// Teardown steps run after the last workflow step (or on failure, if configured).
    #[serde(default)]
    pub teardown: Vec<TeardownStepEntry>,
    /// If true, teardown runs even when the workflow fails.
    #[serde(default)]
    pub teardown_on_failure: bool,
}

/// Validate that no setup or teardown step's overlay list contains a `skill(...)`
/// or `skills(...)` expression. Those overlay types require an agent container and
/// are meaningless on host-executed setup/teardown steps.
///
/// `skills(...)` is checked first so its "removed form" error is reported before
/// the generic "skills not valid on setup/teardown" error.
fn validate_setup_teardown_overlays(wf: &Workflow) -> Result<(), DataError> {
    for (i, entry) in wf.setup.iter().enumerate() {
        if let Some(overlays) = &entry.overlays {
            for overlay in overlays {
                let t = overlay.trim();
                if t.starts_with("skills(") {
                    return Err(DataError::WorkflowState(format!(
                        "setup step {i}: '{overlay}': skills() has been removed; \
                         use skill(*) to mount all skills or skill(name) for a specific named skill — \
                         and only on agent (workflow step) entries, not setup steps"
                    )));
                }
                if t.starts_with("skill(") {
                    return Err(DataError::WorkflowState(format!(
                        "setup step {i}: '{overlay}': skill() overlays are only valid on agent \
                         (workflow step) entries; setup steps do not run agent containers"
                    )));
                }
            }
        }
    }
    for (i, entry) in wf.teardown.iter().enumerate() {
        if let Some(overlays) = &entry.overlays {
            for overlay in overlays {
                let t = overlay.trim();
                if t.starts_with("skills(") {
                    return Err(DataError::WorkflowState(format!(
                        "teardown step {i}: '{overlay}': skills() has been removed; \
                         use skill(*) to mount all skills or skill(name) for a specific named skill — \
                         and only on agent (workflow step) entries, not teardown steps"
                    )));
                }
                if t.starts_with("skill(") {
                    return Err(DataError::WorkflowState(format!(
                        "teardown step {i}: '{overlay}': skill() overlays are only valid on agent \
                         (workflow step) entries; teardown steps do not run agent containers"
                    )));
                }
            }
        }
    }
    Ok(())
}

fn validate_remediation_configs(wf: &Workflow) -> Result<(), DataError> {
    for (i, entry) in wf.setup.iter().enumerate() {
        if let Some(ref rem) = entry.on_failure {
            if rem.max_attempts == 0 {
                return Err(DataError::WorkflowState(format!(
                    "setup step {i}: on_failure.max_attempts must be >= 1, got 0"
                )));
            }
        }
    }
    for (i, entry) in wf.teardown.iter().enumerate() {
        if let Some(ref rem) = entry.on_failure {
            if rem.max_attempts == 0 {
                return Err(DataError::WorkflowState(format!(
                    "teardown step {i}: on_failure.max_attempts must be >= 1, got 0"
                )));
            }
        }
    }
    Ok(())
}

impl Workflow {
    /// Parse a workflow file's *content* given the resolved format.
    pub fn parse(content: &str, format: WorkflowFormat) -> Result<Self, DataError> {
        let wf = match format {
            WorkflowFormat::Toml => parse_toml(content),
            WorkflowFormat::Yaml => parse_yaml(content),
        }?;
        validate_setup_teardown_overlays(&wf)?;
        validate_remediation_configs(&wf)?;
        for (index, entry) in wf.teardown.iter().enumerate() {
            if let Some(request) = &entry.publication {
                if entry.repo.is_none()
                    || !matches!(
                        entry.step,
                        TeardownStep::PushBranch { .. } | TeardownStep::CreatePullRequest { .. }
                    )
                {
                    return Err(DataError::WorkflowState(format!("teardown step {index}: publication requests require an explicit repo and a push_branch or create_pull_request step")));
                }
                let remote =
                    crate::data::workflow_prerequisites::GitRemoteUrl::parse(&request.remote);
                if !crate::data::config::workflows::valid_env_name(&request.token_env)
                    || remote.redacted != request.remote
                    || !matches!(
                        remote.kind,
                        crate::data::workflow_prerequisites::GitRemoteKind::Https { .. }
                    )
                {
                    return Err(DataError::WorkflowState(format!("teardown step {index}: publication requires a credential-free HTTPS remote and a valid token_env")));
                }
            }
        }
        Ok(wf)
    }

    /// Every `repo` selector on agent, setup and teardown steps, with a
    /// human-readable location for diagnostics.
    pub fn repo_selectors(&self) -> Vec<(String, &str)> {
        self.repo_scopes()
            .into_iter()
            .filter_map(|scope| scope.repo.map(|repo| (scope.location, repo)))
            .collect()
    }

    /// The repository scope (`repo` and `repos`) of every agent step, setup
    /// entry and teardown entry, in that order, with its diagnostic location
    /// (`step '<name>'`, `setup step <i>`, `teardown step <i>`).
    pub fn repo_scopes(&self) -> Vec<RepoScopeRef<'_>> {
        let steps = self.steps.iter().map(|step| RepoScopeRef {
            location: format!("step '{}'", step.name),
            repo: step.repo.as_deref(),
            repos: step.repos.as_deref(),
        });
        let setup = self
            .setup
            .iter()
            .enumerate()
            .map(|(i, entry)| RepoScopeRef {
                location: format!("setup step {i}"),
                repo: entry.repo.as_deref(),
                repos: entry.repos.as_deref(),
            });
        let teardown = self
            .teardown
            .iter()
            .enumerate()
            .map(|(i, entry)| RepoScopeRef {
                location: format!("teardown step {i}"),
                repo: entry.repo.as_deref(),
                repos: entry.repos.as_deref(),
            });
        steps.chain(setup).chain(teardown).collect()
    }

    /// The agent a step or `on_failure` remediation runs: its `own` agent,
    /// else the workflow's, else `default` (the invocation's configured
    /// agent: `--agent`, then repo, then global). Every caller that names a
    /// workflow agent uses this one precedence.
    pub fn agent_for<'a>(
        &'a self,
        own: Option<&'a str>,
        default: Option<&'a str>,
    ) -> Option<&'a str> {
        own.or(self.agent.as_deref()).or(default)
    }

    /// The agent an `on_failure` remediation runs: [`Self::agent_for`], else
    /// the fallback agent, so a remediation always has one.
    pub fn remediation_agent<'a>(
        &'a self,
        remediation: &'a RemediationConfig,
        default: Option<&'a str>,
    ) -> &'a str {
        self.agent_for(remediation.agent.as_deref(), default)
            .unwrap_or(crate::data::session::FALLBACK_AGENT)
    }

    /// Every agent the workflow launches, labelled for a refusal: each step
    /// (`workflow step 'x'`) by [`Self::agent_for`], then each `on_failure`
    /// remediation (`setup step 0 on_failure agent`) by
    /// [`Self::remediation_agent`]. A step that resolves to no agent is
    /// refused, naming the agents `paths` has Dockerfiles for. Admission,
    /// the prerequisite plan and the Dockerfile check all read this one list.
    pub fn launched_agents<'a>(
        &'a self,
        default: Option<&'a str>,
        paths: &crate::data::RepoDockerfilePaths,
    ) -> Result<Vec<LaunchedAgent<'a>>, DataError> {
        let mut agents = Vec::new();
        for step in &self.steps {
            let agent = self
                .agent_for(step.agent.as_deref(), default)
                .ok_or_else(|| DataError::WorkflowStepWithoutAgent {
                    step: step.name.clone(),
                    available: paths
                        .discover_agent_dockerfiles()
                        .into_iter()
                        .map(|(name, _)| name)
                        .collect(),
                })?;
            agents.push(LaunchedAgent {
                label: format!("workflow step '{}'", step.name),
                agent,
                source: AgentSource::Step(step),
            });
        }
        for (label, remediation) in self.remediations() {
            agents.push(LaunchedAgent {
                label: format!("{label} on_failure agent"),
                agent: self.remediation_agent(remediation, default),
                source: AgentSource::Remediation(remediation),
            });
        }
        Ok(agents)
    }

    /// Whether any agent of the run uses a settings profile: the command's
    /// `default`, or a step's own.
    pub fn settings_profiles(
        &self,
        default: Option<&crate::data::settings_profile::SettingsProfileName>,
    ) -> Vec<crate::data::settings_profile::SettingsProfileName> {
        let steps = self.steps.iter();
        let mut names: Vec<_> = steps.filter_map(|s| s.settings_profile.clone()).collect();
        names.extend(default.cloned());
        names
    }

    /// Every `on_failure` remediation of a setup or teardown entry, with the
    /// entry it belongs to (`setup step 0`).
    pub fn remediations(&self) -> impl Iterator<Item = (String, &RemediationConfig)> {
        let setup = self.setup.iter().enumerate().filter_map(|(i, e)| {
            e.on_failure
                .as_ref()
                .map(|r| (format!("setup step {i}"), r))
        });
        let teardown = self.teardown.iter().enumerate().filter_map(|(i, e)| {
            e.on_failure
                .as_ref()
                .map(|r| (format!("teardown step {i}"), r))
        });
        setup.chain(teardown)
    }

    /// A settings profile serves one agent container at a time, so two steps
    /// that may run at once (neither depends on the other, directly or
    /// transitively) must not use the same agent with the same profile.
    /// `default_agent` and `default_profile` are what a step without its own
    /// `agent`/`settings_profile` uses; `max_concurrent` of 1 runs every step
    /// alone. The error names both steps and the two ways to fix it, because
    /// a dynamic workflow's leader repairs from it.
    pub fn validate_concurrent_profiles(
        &self,
        default_agent: Option<&str>,
        default_profile: Option<&crate::data::settings_profile::SettingsProfileName>,
        max_concurrent: Option<usize>,
    ) -> Result<(), DataError> {
        if max_concurrent.is_some_and(|n| n <= 1) {
            return Ok(());
        }
        let deps: HashMap<&str, &[String]> = self
            .steps
            .iter()
            .map(|s| (s.name.as_str(), s.depends_on.as_slice()))
            .collect();
        let ancestors = |name: &str| {
            let mut seen = std::collections::HashSet::new();
            let mut stack = vec![name];
            while let Some(current) = stack.pop() {
                for dep in deps.get(current).copied().unwrap_or_default() {
                    if seen.insert(dep.as_str()) {
                        stack.push(dep.as_str());
                    }
                }
            }
            seen
        };
        let scoped: Vec<_> = self
            .steps
            .iter()
            .filter_map(|step| {
                let profile = step.settings_profile.as_ref().or(default_profile)?;
                let agent = self.agent_for(step.agent.as_deref(), default_agent)?;
                Some((step, agent, profile, ancestors(&step.name)))
            })
            .collect();
        for (i, (a, agent, profile, a_up)) in scoped.iter().enumerate() {
            for (b, b_agent, b_profile, b_up) in &scoped[i + 1..] {
                let ordered = a_up.contains(b.name.as_str()) || b_up.contains(a.name.as_str());
                if agent == b_agent && profile == b_profile && !ordered {
                    return Err(DataError::ConcurrentSettingsProfile(Box::new(
                        crate::data::error::ConcurrentSettingsProfile {
                            first: a.name.clone(),
                            second: b.name.clone(),
                            agent: agent.to_string(),
                            profile: profile.to_string(),
                        },
                    )));
                }
            }
        }
        Ok(())
    }

    /// Validate `repo` and `repos` selectors against the invocation's bound
    /// slugs. Callers run it before prerequisites, worktrees or any container.
    ///
    /// `slugs` is `None` for a Default-project session, where any selector is
    /// an error (there are no bindings to select). In a named project, per
    /// entry and first error wins: an empty, duplicate or unknown `repos`
    /// slug; an unknown `repo`; a working directory (`repo`, or `primary`
    /// when absent) outside `repos`. Git fetch/CI steps remain primary-only,
    /// and a secondary push/PR needs its own `publication` block. Validating
    /// a selector never grants authority.
    pub fn validate_repo_selectors(
        &self,
        slugs: Option<&[String]>,
        primary: Option<&str>,
    ) -> Result<(), RepoScopeError> {
        let fail = |location: &str, reason: String| {
            Err(RepoScopeError {
                location: location.to_string(),
                reason,
            })
        };
        let Some(slugs) = slugs else {
            for scope in self.repo_scopes() {
                let location = &scope.location;
                if let Some(repo) = scope.repo {
                    return fail(location, format!(
                        "`repo = \"{repo}\"` is only valid in a named project; this session has no bound repositories"
                    ));
                }
                if scope.repos.is_some() {
                    return fail(location, "`repos` is only valid in a named project; this session has no bound repositories".to_string());
                }
            }
            return Ok(());
        };
        let bound = |slug: &str| slugs.iter().any(|s| s.eq_ignore_ascii_case(slug));
        for scope in self.repo_scopes() {
            let location = &scope.location;
            if let Some(repos) = scope.repos {
                if repos.is_empty() {
                    return fail(
                        location,
                        "`repos` must name at least one project repository; omit it to mount all"
                            .to_string(),
                    );
                }
                for (i, slug) in repos.iter().enumerate() {
                    if repos[..i].iter().any(|s| s.eq_ignore_ascii_case(slug)) {
                        return fail(
                            location,
                            format!("`repos` lists repository `{slug}` more than once"),
                        );
                    }
                }
                if let Some(slug) = repos.iter().find(|slug| !bound(slug)) {
                    return fail(
                        location,
                        format!(
                            "unknown project repository `{slug}` in `repos` (bound: {})",
                            slugs.join(", ")
                        ),
                    );
                }
            }
            if let Some(repo) = scope.repo {
                if !bound(repo) {
                    return fail(
                        location,
                        format!(
                            "unknown project repository `{repo}` (bound: {})",
                            slugs.join(", ")
                        ),
                    );
                }
            }
            let Some(repos) = scope.repos else {
                continue;
            };
            let listed = |slug: &str| repos.iter().any(|s| s.eq_ignore_ascii_case(slug));
            let list = repos.join(", ");
            match (scope.repo, primary) {
                (Some(repo), _) if !listed(repo) => {
                    return fail(location, format!(
                        "`repo = \"{repo}\"` is not in `repos` ({list}); the working-directory repository must be mounted"
                    ));
                }
                (None, Some(primary)) if !listed(primary) => {
                    return fail(location, format!(
                        "`repos` ({list}) omits the primary repository `{primary}`, which is the working directory when `repo` is absent; add `repo` or include it"
                    ));
                }
                (None, None) => {
                    // Refuse rather than guess the working directory.
                    return fail(
                        location,
                        "`repos` needs `repo` because no primary repository is known".to_string(),
                    );
                }
                _ => {}
            }
        }
        let secondary = |repo: &Option<String>| {
            repo.as_deref()
                .is_some_and(|r| !primary.is_some_and(|p| p.eq_ignore_ascii_case(r)))
        };
        for (i, entry) in self.setup.iter().enumerate() {
            if secondary(&entry.repo)
                && matches!(
                    entry.step,
                    SetupStep::PullBranch { .. } | SetupStep::PollCi { .. }
                )
            {
                return fail(&format!("setup step {i}"), format!(
                    "Git fetch/CI steps cannot select secondary repository `{}`; workflow credential grants cover only the primary repository",
                    entry.repo.as_deref().unwrap_or_default()
                ));
            }
        }
        for (i, entry) in self.teardown.iter().enumerate() {
            if secondary(&entry.repo) && matches!(entry.step, TeardownStep::PollCi { .. }) {
                return fail(&format!("teardown step {i}"), format!(
                    "publishing steps cannot select secondary repository `{}`; workflow credential grants cover only the primary repository",
                    entry.repo.as_deref().unwrap_or_default()
                ));
            }
        }
        // A secondary push/PR is admitted only through its own publication
        // request (separate consent and credential). Refuse it here instead of
        // letting it run to a run-time denial after the agents changed files.
        for (i, entry) in self.teardown.iter().enumerate() {
            let action = match entry.step {
                TeardownStep::PushBranch { .. } => "push_branch",
                TeardownStep::CreatePullRequest { .. } => "create_pull_request",
                _ => continue,
            };
            // A publication block's own target and token name are knowable now;
            // refuse them before prerequisites or worktrees, not at teardown.
            if let Some(request) = &entry.publication {
                if !secondary(&entry.repo) {
                    return fail(&format!("teardown step {i}"), "a [teardown.publication] block must select a secondary repository; the primary publishes through the workflow's own credential grants".to_string());
                }
                if !crate::data::project::publication::is_publication_token_env(&request.token_env)
                {
                    return fail(
                        &format!("teardown step {i}"),
                        format!(
                            "publication token_env must be named *{}",
                            crate::data::project::publication::PUBLICATION_TOKEN_ENV_SUFFIX
                        ),
                    );
                }
            }
            if secondary(&entry.repo) && entry.publication.is_none() {
                return fail(&format!("teardown step {i}"), format!(
                    "{action} for secondary repository `{}` needs a [teardown.publication] block; `repo` alone never publishes",
                    entry.repo.as_deref().unwrap_or_default()
                ));
            }
        }
        Ok(())
    }

    /// Convenience: read and parse a workflow from disk.
    pub fn load(path: &Path) -> Result<Self, DataError> {
        let format = detect_format(path)?;
        let content = std::fs::read_to_string(path).map_err(|e| DataError::io(path, e))?;
        Self::parse(&content, format)
    }
}

// ─── TOML/YAML parsers ──────────────────────────────────────────────────────

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawStep {
    #[serde(default)]
    settings_profile: Option<crate::data::settings_profile::SettingsProfileName>,
    name: Option<String>,
    prompt: Option<String>,
    #[serde(default)]
    depends_on: Vec<String>,
    #[serde(default)]
    agent: Option<String>,
    #[serde(default)]
    model: Option<String>,
    #[serde(default)]
    overlays: Option<Vec<String>>,
    #[serde(default)]
    abort_on_failure: bool,
    #[serde(default)]
    read_only_workspace: bool,
    #[serde(default)]
    repo: Option<String>,
    #[serde(default)]
    repos: Option<Vec<String>>,
}

#[derive(Debug, Deserialize)]
struct TomlWorkflow {
    #[serde(default)]
    title: Option<String>,
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    agent: Option<String>,
    #[serde(default)]
    model: Option<String>,
    #[serde(default)]
    overlays: Option<Vec<String>>,
    #[serde(rename = "step", alias = "steps", default)]
    steps: Vec<RawStep>,
    #[serde(default)]
    setup: Vec<SetupStepEntry>,
    #[serde(default)]
    teardown: Vec<TeardownStepEntry>,
    #[serde(default)]
    teardown_on_failure: bool,
}

#[derive(Debug, Deserialize)]
struct YamlWorkflow {
    #[serde(default)]
    title: Option<String>,
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    agent: Option<String>,
    #[serde(default)]
    model: Option<String>,
    #[serde(default)]
    overlays: Option<Vec<String>>,
    #[serde(default)]
    steps: Vec<RawStep>,
    #[serde(default)]
    setup: Vec<SetupStepEntry>,
    #[serde(default)]
    teardown: Vec<TeardownStepEntry>,
    #[serde(default)]
    teardown_on_failure: bool,
}

fn strip_bom(s: &str) -> &str {
    s.strip_prefix('\u{FEFF}').unwrap_or(s)
}

fn raw_to_steps(raw: Vec<RawStep>) -> Result<Vec<WorkflowStep>, DataError> {
    let mut steps = Vec::with_capacity(raw.len());
    for (idx, r) in raw.into_iter().enumerate() {
        let name = r.name.ok_or_else(|| {
            DataError::WorkflowState(format!("step {idx}: missing required field 'name'"))
        })?;
        let prompt_raw = r.prompt.ok_or_else(|| {
            DataError::WorkflowState(format!("step {idx} ('{name}'): missing required 'prompt'"))
        })?;
        let prompt_template = prompt_raw.trim().to_string();
        steps.push(WorkflowStep {
            settings_profile: r.settings_profile,
            name,
            depends_on: r.depends_on,
            prompt_template,
            agent: r.agent,
            model: r.model,
            overlays: r.overlays,
            abort_on_failure: r.abort_on_failure,
            read_only_workspace: r.read_only_workspace,
            repo: r.repo,
            repos: r.repos,
        });
    }
    if steps.is_empty() {
        return Err(DataError::WorkflowState(
            "workflow file contains no steps".into(),
        ));
    }
    Ok(steps)
}

fn parse_toml(content: &str) -> Result<Workflow, DataError> {
    let stripped = strip_bom(content);
    let parsed: TomlWorkflow =
        toml::from_str(stripped).map_err(|e| DataError::WorkflowState(format!("toml: {e}")))?;
    let title = parsed.title.or(parsed.name);
    Ok(Workflow {
        title,
        agent: parsed.agent,
        model: parsed.model,
        overlays: parsed.overlays,
        steps: raw_to_steps(parsed.steps)?,
        setup: parsed.setup,
        teardown: parsed.teardown,
        teardown_on_failure: parsed.teardown_on_failure,
    })
}

fn parse_yaml(content: &str) -> Result<Workflow, DataError> {
    let stripped = strip_bom(content);
    let parsed: YamlWorkflow = serde_yaml::from_str(stripped)
        .map_err(|e| DataError::WorkflowState(format!("yaml: {e}")))?;
    let title = parsed.title.or(parsed.name);
    Ok(Workflow {
        title,
        agent: parsed.agent,
        model: parsed.model,
        overlays: parsed.overlays,
        steps: raw_to_steps(parsed.steps)?,
        setup: parsed.setup,
        teardown: parsed.teardown,
        teardown_on_failure: parsed.teardown_on_failure,
    })
}

#[cfg(test)]
mod read_only_workspace_tests {
    use super::*;
    use crate::data::workspace::WorkspaceAccess;

    const TOML: &str = r#"
title = "review"

[[step]]
name = "plan"
prompt = "Plan it"
read_only_workspace = true

[[step]]
name = "build"
prompt = "Build it"
depends_on = ["plan"]
"#;

    const YAML: &str = r#"
title: review
steps:
  - name: plan
    prompt: Plan it
    read_only_workspace: true
  - name: build
    prompt: Build it
    depends_on: [plan]
"#;

    #[test]
    fn step_field_parses_in_toml_and_yaml_and_defaults_to_false() {
        for (content, format) in [(TOML, WorkflowFormat::Toml), (YAML, WorkflowFormat::Yaml)] {
            let workflow = Workflow::parse(content, format).unwrap();
            assert!(workflow.steps[0].read_only_workspace);
            assert!(!workflow.steps[1].read_only_workspace);
        }
    }

    #[test]
    fn a_non_boolean_value_is_refused_rather_than_treated_as_writable() {
        let content = TOML.replace(
            "read_only_workspace = true",
            "read_only_workspace = \"yes\"",
        );
        assert!(Workflow::parse(&content, WorkflowFormat::Toml).is_err());
    }

    #[test]
    fn serialized_steps_without_the_field_still_deserialize() {
        let step: WorkflowStep =
            serde_json::from_str(r#"{"name":"a","prompt_template":"p"}"#).unwrap();
        assert!(!step.read_only_workspace);
        let json = serde_json::to_value(&step).unwrap();
        assert_eq!(json["read_only_workspace"], false);
    }

    #[test]
    fn step_access_is_read_only_when_either_source_asks() {
        let workflow = Workflow::parse(TOML, WorkflowFormat::Toml).unwrap();
        let (plan, build) = (&workflow.steps[0], &workflow.steps[1]);
        assert!(plan
            .workspace_access(WorkspaceAccess::ReadWrite)
            .is_read_only());
        assert!(plan
            .workspace_access(WorkspaceAccess::ReadOnly)
            .is_read_only());
        assert!(!build
            .workspace_access(WorkspaceAccess::ReadWrite)
            .is_read_only());
        assert!(build
            .workspace_access(WorkspaceAccess::ReadOnly)
            .is_read_only());
    }
}

#[cfg(test)]
mod concurrent_profile_tests {
    use super::*;
    use crate::data::settings_profile::SettingsProfileName;

    fn workflow(steps: &str) -> Workflow {
        Workflow::parse(steps, WorkflowFormat::Toml).unwrap()
    }

    fn profile() -> SettingsProfileName {
        SettingsProfileName::parse("work").unwrap()
    }

    const PARALLEL: &str = r#"
[[step]]
name = "parser"
prompt = "p"

[[step]]
name = "writer"
prompt = "w"
"#;

    #[test]
    fn parallel_steps_sharing_an_agent_and_profile_name_both_steps_and_the_fix() {
        let error = workflow(PARALLEL)
            .validate_concurrent_profiles(Some("claude"), Some(&profile()), None)
            .unwrap_err()
            .to_string();
        for part in [
            "'parser' and 'writer'",
            "agent 'claude'",
            "settings profile 'work'",
            "depends_on = [\"parser\"]",
            "different agent or settings_profile",
        ] {
            assert!(error.contains(part), "{part}: {error}");
        }
    }

    #[test]
    fn ordered_steps_different_agents_or_no_profile_are_accepted() {
        let chained = workflow(
            r#"
[[step]]
name = "a"
prompt = "a"

[[step]]
name = "b"
prompt = "b"
depends_on = ["a"]

[[step]]
name = "c"
prompt = "c"
depends_on = ["b"]
"#,
        );
        let p = profile();
        // Transitively ordered: a → b → c never overlap.
        chained
            .validate_concurrent_profiles(Some("claude"), Some(&p), None)
            .unwrap();
        let parallel = workflow(PARALLEL);
        // No profile in effect.
        parallel
            .validate_concurrent_profiles(Some("claude"), None, None)
            .unwrap();
        // One step at a time.
        parallel
            .validate_concurrent_profiles(Some("claude"), Some(&p), Some(1))
            .unwrap();
        // Different agents hold different profile copies.
        workflow(
            r#"
[[step]]
name = "parser"
prompt = "p"
agent = "codex"

[[step]]
name = "writer"
prompt = "w"
"#,
        )
        .validate_concurrent_profiles(Some("claude"), Some(&p), None)
        .unwrap();
    }

    #[test]
    fn a_step_level_profile_conflicts_only_with_the_same_profile() {
        let steps = r#"
[[step]]
name = "parser"
prompt = "p"
settings_profile = "work"

[[step]]
name = "writer"
prompt = "w"
"#;
        workflow(steps)
            .validate_concurrent_profiles(Some("claude"), None, None)
            .unwrap();
        assert!(workflow(steps)
            .validate_concurrent_profiles(Some("claude"), Some(&profile()), None)
            .is_err());
    }
}
