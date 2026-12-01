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
    /// Named projects only: the bound repository slug this step starts in.
    /// Every repository stays mounted; this selects only the working
    /// directory (`/workspace/repos/<slug>`). Absent = the project's primary.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repo: Option<String>,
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
    #[serde(default)]
    pub abort_on_failure: bool,
    #[serde(default)]
    pub on_failure: Option<RemediationConfig>,
    #[serde(flatten)]
    pub step: TeardownStep,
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
        let mut out = Vec::new();
        for step in &self.steps {
            if let Some(repo) = step.repo.as_deref() {
                out.push((format!("step '{}'", step.name), repo));
            }
        }
        for (i, entry) in self.setup.iter().enumerate() {
            if let Some(repo) = entry.repo.as_deref() {
                out.push((format!("setup step {i}"), repo));
            }
        }
        for (i, entry) in self.teardown.iter().enumerate() {
            if let Some(repo) = entry.repo.as_deref() {
                out.push((format!("teardown step {i}"), repo));
            }
        }
        out
    }

    /// Validate `repo` selectors against the invocation's bound slugs.
    ///
    /// `slugs` is `None` for a Default-project session, where any selector is
    /// an error (there are no bindings to select). In a named project an
    /// unknown slug is an error. Git fetch/CI steps remain primary-only.
    /// Explicit secondary push/PR selectors require separate per-binding
    /// admission; validation of a selector never grants authority.
    pub fn validate_repo_selectors(
        &self,
        slugs: Option<&[String]>,
        primary: Option<&str>,
    ) -> Result<(), DataError> {
        let selectors = self.repo_selectors();
        let Some(slugs) = slugs else {
            if let Some((location, repo)) = selectors.first() {
                return Err(DataError::WorkflowState(format!(
                    "{location}: `repo = \"{repo}\"` is only valid in a named project; this session has no bound repositories"
                )));
            }
            return Ok(());
        };
        for (location, repo) in &selectors {
            if !slugs.iter().any(|s| s.eq_ignore_ascii_case(repo)) {
                return Err(DataError::WorkflowState(format!(
                    "{location}: unknown project repository `{repo}` (bound: {})",
                    slugs.join(", ")
                )));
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
                return Err(DataError::WorkflowState(format!(
                    "setup step {i}: Git fetch/CI steps cannot select secondary repository `{}`; workflow credential grants cover only the primary repository",
                    entry.repo.as_deref().unwrap_or_default()
                )));
            }
        }
        for (i, entry) in self.teardown.iter().enumerate() {
            if secondary(&entry.repo) && matches!(entry.step, TeardownStep::PollCi { .. }) {
                return Err(DataError::WorkflowState(format!(
                    "teardown step {i}: publishing steps cannot select secondary repository `{}`; workflow credential grants cover only the primary repository",
                    entry.repo.as_deref().unwrap_or_default()
                )));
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
