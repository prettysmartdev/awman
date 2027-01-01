//! `ExecWorkflowCommand` — run a workflow file.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use serde::Serialize;

pub(crate) use prepare::{finish_cancelled_cleanup, workflow_effective_config};

use crate::command::commands::launch_policy::LaunchPolicy;
use crate::command::commands::mount_scope::MountScope;
use crate::command::commands::worktree_lifecycle::{
    FinalizePolicy, WorktreeLifecycle, WorktreeLifecycleFrontend,
};
use crate::command::commands::Command;
use crate::command::commands::{parse_overlay_list_with_env, TypedOverlay};
use crate::command::dispatch::{BuildContext, Engines};
use crate::command::error::CommandError;
use crate::data::message::{MessageLevel, UserMessage, UserMessageSink};
use crate::data::session::Session;
use crate::data::workflow_definition::{Workflow, WorkflowStep};
use crate::data::workflow_prompt_template::{substitute_prompt, WorkItemContext};
use crate::data::workflow_state::PhaseKind;
use crate::engine::agent::AgentRunOptions;
use crate::engine::agent_runtime::frontend::AgentFrontend;
use crate::engine::auth::keychain::refreshable_spec_for;
use crate::engine::container::options::PlanMode;
use crate::engine::error::EngineError;
use crate::engine::workflow::actions::{
    AvailableActions, CountdownKind, NextAction, WorkflowOutcome,
};
use crate::engine::workflow::factory::{AgentExecutionFactory, WorkflowRuntimeContext};
use crate::engine::workflow::frontend::WorkflowFrontend;
use crate::engine::workflow::{EngineRequest, WorkflowEngine};

use super::dynamic_repair::{RepairDecision, WorkflowRepairLoop};
use super::worktree_overlay::worktree_git_overlay;

#[derive(Debug, Clone)]
pub struct ExecWorkflowCommandFlags {
    /// The positional workflow path. `None` is only valid with `--dynamic`,
    /// where the leader agent generates the workflow file. Non-dynamic
    /// invocations with `None` produce the existing missing-required-argument
    /// error.
    pub workflow: Option<PathBuf>,
    /// Raw `--work-item` reference, as the user wrote it (WI 0147).
    pub work_item: Option<String>,
    pub non_interactive: bool,
    pub plan: bool,
    pub allow_docker: bool,
    pub worktree: bool,
    pub yolo: bool,
    /// `--yolo` was supplied by the caller, not a frontend default.
    pub yolo_explicit: bool,
    pub auto: bool,
    /// `--auto` was supplied by the caller, not a frontend default.
    pub auto_explicit: bool,
    pub agent: Option<String>,
    pub model: Option<String>,
    pub launch_mode: Option<crate::data::config::agents::LaunchMode>,
    pub overlay: Vec<String>,
    /// `--agent-flag` values for the workflow's default agent; `None` lets
    /// config `agents.flags` apply.
    pub agent_flags: Option<Vec<String>>,
    pub max_concurrent: Option<usize>,
    /// When true, a leader agent designs and runs a workflow for the work item.
    /// Implies `--yolo`, `--worktree`, and `context(workflow)`.
    pub dynamic: bool,
    /// Raw `agent::model` string for the dynamic leader agent. Only valid with
    /// `--dynamic`.
    pub leader: Option<String>,
    /// `--on-dirty-merge-target`; `None` lets config and the host default apply.
    pub on_dirty_merge_target: Option<crate::data::config::worktree::OnDirtyMergeTarget>,
    /// `--on-merge-failure`; `None` lets config and the host default apply.
    pub on_merge_failure: Option<crate::data::config::worktree::OnMergeFailure>,
    /// `--on-existing-worktree`; `None` (absent or `ask`) lets the host ask or
    /// answer from its headless profile.
    pub on_existing_worktree:
        Option<crate::command::commands::worktree_lifecycle::ExistingWorktreeDecision>,
    /// `--prerequisite-*` and `--check-prerequisites` (WI 0149). A value is an
    /// explicit grant or denial; `--yes` never grants a credential.
    pub prerequisites: Box<crate::data::config::flags::PrerequisiteFlags>,
    /// Captured prerequisite choices layered under flags.
    pub stored_prerequisite_policy: Option<Box<crate::data::config::workflows::PrerequisitePolicy>>,
    pub overlay_source: crate::data::config::overlays::OverlaySource,
}

pub use crate::data::config::leader_spec::LeaderSpec;

/// Parse a `--leader` value of the form `agent::model`, with the flag's own
/// wording for a malformed one.
///
/// The shape rule is [`LeaderSpec::parse`]'s, in Layer 0 (WI 0114 F-51); this
/// is the flag's error message and nothing else.
pub(crate) fn parse_leader_flag(raw: &str) -> Result<LeaderSpec, CommandError> {
    LeaderSpec::parse(raw).map_err(|_| CommandError::InvalidFlagValue {
        command: vec!["exec".into(), "workflow".into()],
        flag: "leader".into(),
        reason: format!("expected agent::model (e.g. claude::claude-opus-4-8), got {raw:?}"),
    })
}

#[derive(Debug, Clone, Serialize)]
pub struct ExecWorkflowOutcome {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub leader_verdict: Option<crate::data::leader_verdict::LeaderVerdict>,
    pub workflow: String,
    pub exit_code: Option<i32>,
    pub worktree_used: bool,
    /// The prerequisite report, set for `--check-prerequisites`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub prerequisites: Option<crate::data::workflow_prerequisites::WorkflowPrerequisiteReport>,
}

#[derive(Debug, Clone, Serialize)]
pub struct WorkflowSummary {
    pub steps_completed: usize,
    pub steps_failed: usize,
}

/// Per-command frontend trait: supertrait composition of every Layer 1 and
/// Layer 2 trait that `ExecWorkflowCommand` calls during its lifecycle.
#[async_trait]
pub trait ExecWorkflowCommandFrontend:
    crate::command::launch::LaunchReportFrontend
    + AgentFrontend
    + WorkflowFrontend
    + WorktreeLifecycleFrontend
    + crate::command::commands::workflow_prerequisites::WorkflowPrerequisiteFrontend
    + Send
    + Sync
    + std::any::Any
{
    /// The frontend this command runs against, once dispatch has resolved its
    /// flags and arguments on `self`. A frontend with chrome of its own for
    /// workflows wraps itself here; the others run as they are.
    fn into_exec_workflow_frontend(self) -> Box<dyn ExecWorkflowCommandFrontend>
    where
        Self: Sized + 'static,
    {
        Box::new(self)
    }

    /// Install the invocation's answer profile before any questions are asked.
    /// Already-unattended frontends may supply their profile at construction.
    /// An interactive frontend must implement this hook or refuse the run.
    fn configure_preset_answers(
        &mut self,
        _answers: &crate::command::headless::HeadlessDefaults,
    ) -> Result<(), CommandError> {
        if self.supports_interactive_recovery() || self.can_ask_prerequisites() {
            return Err(CommandError::PresetAnswerMissing {
                question: "workflow frontend answer profile".into(),
            });
        }
        Ok(())
    }

    fn report_workflow_summary(&mut self, summary: &WorkflowSummary);

    fn report_workflow_context_path(&mut self, _host_path: &std::path::Path) {}

    /// Persist teardown inputs before starting work on a durable API command.
    fn record_cancel_cleanup(
        &mut self,
        _cleanup: &crate::data::workflow_cleanup::WorkflowCleanup,
    ) -> Result<(), CommandError> {
        Ok(())
    }

    /// The recorded cancel cleanup did not run and is still owed.
    fn keep_cancel_cleanup(&mut self) {}

    /// An interactive setup/teardown container has exited. The default
    /// reports it as an ordinary container exit, which closes the TUI's
    /// container window; the CLI also releases the terminal here.
    fn report_phase_step_container_exited(&mut self, _kind: PhaseKind, exit_code: i32) {
        self.report_container_exited(exit_code);
    }

    /// A previous run of this workflow left resumable state on disk. Offer to
    /// pick it back up from one of the named steps, to discard that state and
    /// start over, or to cancel the command (WI-0115 §2).
    ///
    /// Both `exec workflow` and `exec workflow --dynamic` ask this same
    /// question, with the same offered start points, so the two modes behave
    /// identically on a resume. Both ask it before anything is created on
    /// disk, so [`WorkflowResumeDecision::Cancel`] can back out of the whole
    /// command leaving the previous run exactly as it was.
    fn ask_workflow_resume(
        &mut self,
        prompt: &WorkflowResumePrompt,
    ) -> Result<WorkflowResumeDecision, CommandError>;

    /// This command is a later attempt of one that a restart interrupted
    /// after its workflow had saved progress. Saved state that shows every
    /// step finished is then this command's own, and its steps are not run a
    /// second time.
    fn continues_interrupted_run(&self) -> bool {
        false
    }

    /// This command is a later attempt of one that a restart interrupted, and
    /// that attempt left the command's own worktree. `--on-existing-worktree`
    /// was about what was there before the command first ran, so it no longer
    /// applies: the command goes on in its worktree.
    fn continues_own_worktree(&self) -> bool {
        false
    }

    /// The previous run's worktree is on disk but the run cannot be resumed —
    /// `reason` says what is missing or why. Frontends that can block should
    /// state it and wait for the user to acknowledge before a fresh dynamic
    /// workflow starts; the rest return immediately.
    fn notify_dynamic_workflow_resume_unavailable(
        &mut self,
        work_item: &str,
        reason: &str,
    ) -> Result<(), CommandError>;
}

/// One start point offered by the workflow resume prompt.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkflowResumeStep {
    /// The step's name, verbatim from the saved workflow.
    pub name: String,
    /// Why it is on offer — "the step that failed", "the step before it",
    /// "the step after it".
    pub role: String,
}

/// Everything a frontend needs to render the workflow resume prompt.
///
/// All copy lives here — frontends render these strings rather than composing
/// their own, so the prompt reads identically in the TUI, the CLI, and the API,
/// and in dynamic and non-dynamic mode alike. (Same contract as
/// [`PostWorkflowWorktreePrompt`](super::worktree_lifecycle::PostWorkflowWorktreePrompt).)
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkflowResumePrompt {
    /// Title of the saved workflow.
    pub workflow_name: String,
    /// The work item this run is bound to, when there is one.
    pub work_item: Option<u32>,
    /// The worktree the previous run left behind, when the run used one.
    pub work_item_key: Option<String>,
    pub worktree_path: Option<PathBuf>,
    /// True when this is a `--dynamic` resume, meaning accepting it also skips
    /// a leader-design pass.
    pub dynamic: bool,
    pub completed_steps: usize,
    pub total_steps: usize,
    /// Offered start points, in order: the step the run stopped on, the step
    /// before it, the step after it. Never empty, and never longer than three.
    pub start_points: Vec<WorkflowResumeStep>,
    /// Title shown at the top of the dialog.
    pub title: String,
    /// Body text rendered above the choices.
    pub body: String,
    /// Label for the "do not resume" choice.
    pub fresh_label: String,
}

impl WorkflowResumePrompt {
    /// Build the prompt, composing its user-facing copy.
    pub fn new(
        workflow_name: String,
        work_item: Option<u32>,
        worktree_path: Option<PathBuf>,
        dynamic: bool,
        completed_steps: usize,
        total_steps: usize,
        start_points: Vec<WorkflowResumeStep>,
    ) -> Self {
        let what = if dynamic {
            "dynamic run".to_string()
        } else {
            format!("run of '{workflow_name}'")
        };
        let mut body = format!("A previous {what} left resumable state on disk.\n\n");
        if !dynamic {
            body.push_str(&format!("Workflow: {workflow_name}\n"));
        }
        if let Some(wi) = work_item {
            body.push_str(&format!("Work item: {wi:04}\n"));
        }
        if let Some(path) = &worktree_path {
            body.push_str(&format!("Worktree: {}\n", path.display()));
        }
        body.push_str(&format!(
            "Progress: {completed_steps}/{total_steps} step(s) completed.\n\n\
             Resume it from one of these steps, or start over?"
        ));
        let fresh_label = if dynamic {
            "Start a fresh dynamic workflow".to_string()
        } else {
            "Discard the saved state and start over".to_string()
        };
        Self {
            title: if dynamic {
                "Resume previous dynamic workflow?".to_string()
            } else {
                "Resume previous workflow?".to_string()
            },
            body,
            fresh_label,
            workflow_name,
            work_item,
            work_item_key: None,
            worktree_path,
            dynamic,
            completed_steps,
            total_steps,
            start_points,
        }
    }

    pub fn with_work_item_key(mut self, key: Option<String>) -> Self {
        if let Some(key) = &key {
            if self.work_item.is_none() {
                self.body.insert_str(0, &format!("Work item: {key}\n\n"));
            }
        }
        self.work_item_key = key;
        self
    }

    pub fn with_work_item_context(mut self, item: Option<&WorkItemContext>) -> Self {
        if let Some(item) = item {
            self.body
                .insert_str(0, &format!("Source: {}\n\n", item.source_id));
            if self.work_item.is_none() {
                self.body
                    .insert_str(0, &format!("Work item: {}\n\n", item.display_label()));
            }
            self.work_item_key = Some(item.key.clone());
        }
        self
    }

    /// The unattended answer: pick up at the step the previous run stopped on,
    /// which is always the first offered start point. Frontends with nobody to
    /// ask use this rather than discarding the saved work. Falls back to
    /// starting over only if nothing was offered — which the command layer
    /// never does, since an empty list is retired before the prompt is raised.
    pub fn resume_from_stop_point(&self) -> WorkflowResumeDecision {
        self.start_points
            .first()
            .map(|p| WorkflowResumeDecision::ResumeFrom(p.name.clone()))
            .unwrap_or(WorkflowResumeDecision::Fresh)
    }

    /// The choice labels, in the order a frontend should number them: one per
    /// start point, then the "start over" option last.
    pub fn choice_labels(&self) -> Vec<String> {
        self.start_points
            .iter()
            .map(|p| format!("Resume from '{}' ({})", p.name, p.role))
            .collect()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WorkflowResumeDecision {
    /// Resume the saved run, starting from this step.
    ResumeFrom(String),
    /// Discard the saved state and start over. In dynamic mode that also means
    /// a leader designs a new workflow.
    Fresh,
    /// Cancel the command outright: run nothing and change nothing. The saved
    /// state and (in dynamic mode) the saved `workflow.toml` are left exactly
    /// as they were, so the same choice is on offer next time.
    ///
    /// This is what Esc means on the prompt. Discarding a previous run's
    /// progress — and, in dynamic mode, a paid-for leader design — is not
    /// something to do by dismissing a dialog, so the destructive answer has
    /// to be chosen deliberately.
    Cancel,
}

/// A workflow admitted by the caller that runs it ([`ExecWorkflowCommand::with_caller_admission`]).
#[derive(Debug, Clone)]
pub(crate) struct CallerAdmission {
    /// The workflow as it was admitted: what the command runs. The
    /// workflow path only names the run's worktree and state.
    pub workflow: Workflow,
    /// Its agents as admission admitted them.
    pub agents: Vec<crate::command::commands::workflow_admission::WorkflowAgent>,
    /// The caller made every agent image of this workflow ready (refreshing
    /// stale images once and reporting builds against its own run), so the
    /// prerequisite step only reports their readiness.
    pub images_prepared: bool,
}

pub struct ExecWorkflowCommand {
    /// Shared by the leader, every repair, admission and every step of this invocation.
    host_settings: crate::command::launch::HostSettingsDecisions,
    profile_owner: bool,
    publication_owner: bool,
    settings_profile: Option<crate::data::settings_profile::SettingsProfileName>,
    flags: ExecWorkflowCommandFlags,
    engines: Engines,
    session: Session,
    /// Caller-supplied naming and attribution for every launch.
    container_identity: Option<crate::command::launch::ContainerIdentity>,
    leader_inputs: Option<LeaderInputs>,
    leader_verdict_gate: Option<LeaderVerdictGate>,
    preset_answers: Option<crate::command::headless::HeadlessDefaults>,
    prerequisite_origin: Option<crate::data::workflow_prerequisites::PrerequisiteOrigin>,
    workflow_started: Option<leader_inputs::WorkflowStarted>,
    /// Optional persistent host directory mounted at context(workflow).
    durable_context_dir: Option<PathBuf>,
    /// Optional root from which the run's images were prepared.
    image_root: Option<PathBuf>,
    /// An admitted workflow supplied by a caller or the leader drive.
    caller_admission: Option<Box<CallerAdmission>>,
    prepared_image_agents: Vec<String>,
    /// Which workflow prerequisites apply to this run's captured root.
    prerequisite_scope: crate::command::commands::workflow_prerequisites::PrerequisiteScope,
    /// Optional separate root for workflow-state bookkeeping.
    workflow_state_root: Option<PathBuf>,
    /// The shared session to mirror the run's summary into.
    managed_session: Option<Arc<tokio::sync::RwLock<Session>>>,
    /// Fired by the owner when the invocation is cancelled.
    cancel: tokio_util::sync::CancellationToken,
    /// Which frontend runs this command: picks the headless profile the
    /// workflow prerequisite flow answers from when nobody can be asked.
    /// Mounted read-write at `/awman/output` into the leader and every step
    /// container (WI 0137 §3). Set only under the API.
    output_dir: Option<PathBuf>,
    frontend_kind: crate::command::dispatch::catalogue::FrontendKind,
    /// The command-level `--read-only-workspace` (WI 0152). Each step's own
    /// `read_only_workspace` and a pulled lease's read-only engine can only
    /// make a step stricter than this, never more permissive.
    workspace_access: crate::data::workspace::WorkspaceAccess,
}

impl ExecWorkflowCommand {
    pub fn new(flags: ExecWorkflowCommandFlags, engines: Engines, session: Session) -> Self {
        Self {
            host_settings: Default::default(),
            profile_owner: true,
            publication_owner: false,
            settings_profile: None,
            flags,
            engines,
            session,
            container_identity: None,
            leader_inputs: None,
            leader_verdict_gate: None,
            preset_answers: None,
            prerequisite_origin: None,
            workflow_started: None,
            durable_context_dir: None,
            image_root: None,
            caller_admission: None,
            prepared_image_agents: Vec::new(),
            prerequisite_scope: Default::default(),
            workflow_state_root: None,
            managed_session: None,
            cancel: tokio_util::sync::CancellationToken::new(),
            frontend_kind: crate::command::dispatch::catalogue::FrontendKind::Cli,
            output_dir: None,
            workspace_access: Default::default(),
        }
    }

    /// Mount the workspace read-only for every agent step
    /// (`--read-only-workspace`, WI 0152).
    pub fn with_workspace_access(
        mut self,
        access: crate::data::workspace::WorkspaceAccess,
    ) -> Self {
        self.workspace_access = access;
        self
    }

    /// The access every agent of this run is admitted and launched with: the
    /// requested access, narrowed by a read-only lease engine. Computed here
    /// once; a step's own field can only narrow it further.
    pub(crate) fn access(&self) -> crate::data::workspace::WorkspaceAccess {
        crate::command::commands::workspace_access::effective_access(
            self.workspace_access,
            &self.engines.agent_engine,
        )
    }

    pub fn workspace_access(&self) -> crate::data::workspace::WorkspaceAccess {
        self.workspace_access
    }

    /// Mount `dir` at `/awman/output` into every agent container of the run
    /// (WI 0137 §3).
    pub fn with_output_dir(mut self, dir: Option<PathBuf>) -> Self {
        self.output_dir = dir;
        self
    }

    /// Mirror this run's summary into the shared session it belongs to.
    pub fn mirroring_into(mut self, session: Arc<tokio::sync::RwLock<Session>>) -> Self {
        self.managed_session = Some(session);
        self
    }

    /// Construct from the catalogue-resolved input (WI 0113 F-10).
    ///
    /// `--yolo` and `--auto` declare `implies: ["worktree"]`, so `worktree`
    /// arrives already set and no implication is re-derived here. The two
    /// checks that remain are genuine command-layer policy: the WI-0092
    /// dynamic/leader relationships, and the positional path that only a
    /// non-dynamic run requires (the catalogue marks it optional so
    /// `--dynamic` may omit it).
    pub fn from_input(ctx: &BuildContext) -> Result<Self, CommandError> {
        use crate::command::commands::workflow_prerequisites as prerequisites_flow;
        let mut prerequisites = prerequisites_flow::parse_prerequisite_flags(ctx, true)?;
        // An API client may only narrow what the server grants (WI 0149 §6).
        let ceiling = prerequisites_flow::remote_ceiling(&ctx.session);
        prerequisites_flow::check_flag_widening(ctx.caller.frontend(), &prerequisites, &ceiling)?;
        prerequisites_flow::apply_identity_ceiling(
            ctx.caller.frontend(),
            &mut prerequisites,
            &ceiling,
        );
        let flags = ExecWorkflowCommandFlags {
            prerequisites: Box::new(prerequisites),
            stored_prerequisite_policy: None,
            overlay_source: crate::data::config::overlays::OverlaySource::Cli,
            workflow: ctx.args.get("workflow").map(PathBuf::from),
            work_item: ctx.flags.string("work-item"),
            non_interactive: ctx.flags.bool("headless"),
            plan: ctx.flags.bool("plan"),
            allow_docker: crate::command::commands::launch_policy::effective_docker_grant(
                &ctx.session,
                ctx.flags.strs("overlay"),
            )?,
            worktree: ctx.flags.bool("worktree"),
            yolo: ctx.flags.bool("yolo"),
            yolo_explicit: ctx.flags.explicit("yolo"),
            auto: ctx.flags.bool("auto"),
            auto_explicit: ctx.flags.explicit("auto"),
            agent: ctx.flags.string("agent"),
            model: ctx.flags.string("model"),
            launch_mode: None, // `--set agents.launchMode=…` (WI 0139)
            overlay: ctx.flags.strs("overlay").to_vec(),
            agent_flags: crate::command::dispatch::parse_agent_flags(
                ctx.flags.strs("agent-flag"),
                &ctx.path(),
            )?,
            max_concurrent: None, // `--set workflows.maxConcurrentSteps=…` (WI 0139)
            dynamic: ctx.flags.bool("dynamic"),
            leader: ctx.flags.string("leader"),
            on_dirty_merge_target: crate::command::dispatch::parse_on_dirty_merge_target(
                ctx.flags.string("on-dirty-merge-target"),
                &ctx.path(),
            )?,
            on_merge_failure: crate::command::dispatch::parse_on_merge_failure(
                ctx.flags.string("on-merge-failure"),
                &ctx.path(),
            )?,
            on_existing_worktree: crate::command::dispatch::parse_on_existing_worktree(
                ctx.flags.string("on-existing-worktree"),
                &ctx.path(),
            )?,
        };
        validate_dynamic_flags(&flags, ctx.session.inline_work_item().is_some())?;
        let workspace_access = crate::data::workspace::WorkspaceAccess::from_read_only(
            ctx.flags
                .bool(crate::data::workspace::READ_ONLY_WORKSPACE_FLAG),
        );
        crate::command::commands::workspace_access::check_workflow_flags(
            workspace_access,
            flags.dynamic,
        )?;
        if !flags.dynamic && flags.workflow.is_none() {
            return Err(CommandError::missing_required_argument(
                &ctx.path(),
                "workflow",
            ));
        }
        Ok(Self::new(flags, ctx.engines.clone(), ctx.session.clone())
            .with_frontend_kind(ctx.caller.frontend())
            .with_profile_owner(ctx.caller.profile_owner())
            .with_publication_owner(ctx.project_local_owner)
            .mirroring_into(Arc::clone(&ctx.managed_session))
            .with_cancellation(ctx.cancel.clone())
            .with_output_dir(ctx.output_dir.clone())
            .with_settings_profile(crate::command::commands::launch_policy::settings_profile::ProfileRequest::from_context(ctx)?.name)
        .with_workspace_access(workspace_access))
    }

    /// Supply a resolved detached leader.
    pub(crate) fn with_leader_inputs(mut self, inputs: LeaderInputs) -> Self {
        self.leader_inputs = Some(inputs);
        self
    }

    pub fn with_leader_verdict_gate(mut self, gate: LeaderVerdictGate) -> Self {
        self.leader_verdict_gate = Some(gate);
        self
    }

    pub fn with_prerequisite_origin(
        mut self,
        origin: crate::data::workflow_prerequisites::PrerequisiteOrigin,
    ) -> Self {
        self.prerequisite_origin = Some(origin);
        self
    }

    pub fn with_preset_answers(
        mut self,
        answers: crate::command::headless::HeadlessDefaults,
    ) -> Self {
        self.preset_answers = Some(answers);
        self
    }

    pub(crate) fn with_workflow_started(
        mut self,
        callback: leader_inputs::WorkflowStarted,
    ) -> Self {
        self.workflow_started = Some(callback);
        self
    }

    fn unattended(&self, frontend: &dyn ExecWorkflowCommandFrontend) -> bool {
        self.flags.non_interactive
            || self.preset_answers.is_some()
            || !frontend.supports_interactive_recovery()
    }

    pub fn with_container_identity(
        mut self,
        identity: crate::command::launch::ContainerIdentity,
    ) -> Self {
        self.container_identity = Some(identity);
        self
    }

    /// Override the context(workflow) host directory for every launch.
    pub fn with_durable_context_dir(mut self, workspace: PathBuf) -> Self {
        self.durable_context_dir = Some(workspace);
        self
    }

    /// Pin the images prepared for this run.
    pub(crate) fn with_lease_images(
        mut self,
        images: crate::data::worker::lease_images::LeaseImageBinding,
    ) -> Self {
        self.session.set_lease_images(images);
        self
    }

    /// The root used to resolve setup and teardown phase images.
    pub fn with_image_root(mut self, image_root: PathBuf) -> Self {
        self.image_root = Some(image_root);
        self
    }

    /// Run an already admitted workflow without reading and admitting it again.
    pub(crate) fn with_caller_admission(mut self, admission: CallerAdmission) -> Self {
        self.caller_admission = Some(Box::new(admission));
        self
    }

    /// The typed applicability of workflow prerequisites to this run's root,
    /// applied by the prerequisite flow at run start, after generation and
    /// before teardown. A failing Git step still fails visibly as a step.
    pub fn with_prerequisite_scope(
        mut self,
        scope: crate::command::commands::workflow_prerequisites::PrerequisiteScope,
    ) -> Self {
        self.prerequisite_scope = scope;
        self
    }

    /// Root workflow-state bookkeeping outside the mounted workspace.
    pub fn with_workflow_state_root(mut self, root: PathBuf) -> Self {
        self.workflow_state_root = Some(root);
        self
    }

    /// Observe `token`: once it fires the workflow stops its containers, runs
    /// teardown in cancelled mode and ends with exit code 130.
    pub fn with_cancellation(mut self, token: tokio_util::sync::CancellationToken) -> Self {
        self.cancel = token;
        self
    }

    /// Record the policy context of the command's frontend.
    pub fn with_frontend_kind(
        mut self,
        kind: crate::command::dispatch::catalogue::FrontendKind,
    ) -> Self {
        self.frontend_kind = kind;
        self
    }

    /// Explicit project-owner authority, supplied by the dispatch admission context.
    pub fn with_publication_owner(mut self, owner: bool) -> Self {
        self.publication_owner = owner;
        self
    }

    pub fn with_profile_owner(mut self, owner: bool) -> Self {
        self.profile_owner = owner;
        self
    }
    pub fn with_settings_profile(
        mut self,
        name: Option<crate::data::settings_profile::SettingsProfileName>,
    ) -> Self {
        self.settings_profile = name;
        self
    }
    pub fn flags(&self) -> &ExecWorkflowCommandFlags {
        &self.flags
    }
}

// ─── Module layout (WI 0114 F-51) ────────────────────────────────────────────
//
// This file keeps the types and the command's constructors; the rest of a
// 7,000-line file lives in five child modules and a test module. They are
// private: `ExecWorkflowCommand` and every public type are declared here, so
// the module's external surface is unchanged.
pub(crate) mod dynamic;
mod leader_gate;
mod leader_inputs;
pub use leader_gate::LeaderVerdictGate;
pub(crate) use leader_inputs::LeaderInputs;
mod execute;
mod factory;

mod exclusions;
mod merge_fix_prompt;
pub(crate) mod phase_container;
mod prepare;
mod prerequisites;
pub(crate) mod project;
mod publication;
mod resume_project;
mod shared_frontend;
pub(crate) use shared_frontend::SharedWorkflowFrontend;

#[cfg(test)]
mod contract_tests;
#[cfg(test)]
mod dockerfile_preflight_contracts;
#[cfg(test)]
mod session_contracts;

// The child modules' items are `pub(super)`; re-exporting them here is what
// lets each one say `use super::*;` and see the others, exactly as they all
// saw each other when this was one file.
pub(super) use factory::*;
pub(super) use prepare::*;
pub(super) use prerequisites::*;
pub(super) use project::*;
// Named-project step launch selection (WI 0045 §12.1, WI 0119): one plan per
// invocation, narrowed per entry; `repo` chooses the cwd, `repos` the mounts.
pub use factory::step_project_view;
pub use project::project_guest_path;

// Q13: the preflight helpers live in `commands::workflow_preflight` so the
// squad evaluator can reach them without importing from this command. They are
// re-exported here because this module's own code uses them throughout.
pub(super) use crate::command::commands::workflow_preflight::*;
