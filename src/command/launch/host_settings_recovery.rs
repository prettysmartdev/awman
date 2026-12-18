//! Host-settings budget recovery (WI 0165, design.md "Host settings
//! delivery" → *Recovery*; cli.md "Host settings copy budgets and recovery").
//!
//! The copy policy of a launch is resolved once, through
//! [`HostSettingsDecisions::policy_for`], and the same value reaches
//! custom-agent preflight, overlay staging and session-storage seeding. When
//! a copy exceeds its budget the engine returns the typed
//! [`HostSettingsBudgetExceeded`] report and nothing else; the shared build
//! step and admission hand it to [`HostSettingsRecovery::resolve`], which is
//! the one owner of what happens next:
//!
//! - a person at an interactive frontend is walked through the stages of
//!   [`HostSettingsRecoveryPrompt`] (overview, sizes, limits, exclusions,
//!   save scope and review), each worded by `command::prompts` and each
//!   answer validated here;
//! - everybody else (`--headless`, `--json`, the API, workers, squad runs,
//!   queued jobs) gets [`CommandError::HostSettingsBudget`] at once, with a
//!   bounded size inventory and generated remediation commands.
//!
//! A one-launch answer is recorded in the invocation's
//! [`HostSettingsDecisions`] and never written anywhere. Saving writes only
//! `agents.hostSettings.overrides.<agent>` through the Layer 0 save plan,
//! after an explicit review, and only for a caller that may write the
//! owner's configuration. Nothing here raises a limit or chooses a path by
//! itself, and a retry re-runs only option resolution and staging.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use tokio_util::sync::CancellationToken;

use super::build::LaunchReports;
use crate::command::dispatch::Engines;
use crate::command::error::CommandError;
use crate::command::prompts;
use crate::data::config::host_settings::{
    HostCopyAdjustment, HostCopyPolicy, HostCopySavePlan, HostExcludePath, PolicySource,
};
use crate::data::config::units::Size;
use crate::data::host_settings_recovery::{
    ExclusionEntry, ExclusionsAction, HostSettingsRecoveryAnswer as Answer,
    HostSettingsRecoveryPrompt as Stage, OverviewAction, RejectedInput, RootUsage, SizesAction,
};
use crate::data::host_settings_report::{
    display_path, BudgetDimension, HostSettingsBudgetExceeded, InventoryBounds, InventoryStop,
    SizeInventory,
};
use crate::data::host_settings_report::{HostSettingsBudgetFailure, HostSettingsRemediation};
use crate::data::message::{MessageLevel, UserMessage};
use crate::data::session::{AgentName, Session};
use crate::engine::agent::definition::{AgentDefinition, AgentOrigin};

/// A command invocation's launch-scoped host-settings adjustments, keyed by
/// agent. Cheap to clone; shared by admission and every build of the
/// invocation (a workflow's steps). Never persisted, never shared with
/// another invocation, tab or concurrent command.
#[derive(Clone, Default)]
pub struct HostSettingsDecisions {
    adjustments: Arc<Mutex<BTreeMap<String, HostCopyAdjustment>>>,
    interview: Arc<tokio::sync::Mutex<()>>,
}

impl HostSettingsDecisions {
    /// The one policy for a launch of `agent`: resolved from the session's
    /// effective configuration (`OverlayEngine::host_copy_policy`, the
    /// catalogue's defaults and precedence) with this invocation's
    /// adjustment applied.
    pub fn policy_for(
        &self,
        engines: &Engines,
        session: &Session,
        agent: &AgentName,
        definition: &AgentDefinition,
    ) -> Result<Arc<HostCopyPolicy>, CommandError> {
        let base = engines.overlay_engine.host_copy_policy(
            &session.effective_config(),
            agent,
            definition,
        )?;
        match self.adjustment(agent) {
            Some(adjustment) if !adjustment.is_empty() => Ok(Arc::new(
                base.adjusted(&adjustment, &definition.host_settings_roots())?,
            )),
            _ => Ok(base),
        }
    }

    /// This invocation's adjustment for `agent`, if one was chosen.
    pub fn adjustment(&self, agent: &AgentName) -> Option<HostCopyAdjustment> {
        self.adjustments
            .lock()
            .ok()
            .and_then(|map| map.get(agent.as_str()).cloned())
    }

    fn record(&self, agent: &AgentName, adjustment: HostCopyAdjustment) {
        if let Ok(mut map) = self.adjustments.lock() {
            map.insert(agent.as_str().to_owned(), adjustment);
        }
    }
}

/// What the caller may do. Computed by Layer 2 from the launch and its
/// caller, never by a frontend.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct RecoveryAuthority {
    /// A person may be asked (the frontend still decides whether one is
    /// there). Never for queued, squad or admitted-job launches.
    pub may_ask: bool,
    /// The local owner's configuration may be written.
    pub may_save: bool,
}

impl RecoveryAuthority {
    /// Never asks, never saves.
    pub const UNATTENDED: Self = Self {
        may_ask: false,
        may_save: false,
    };

    /// A launch by the session's own user. Unattended mode is enforced here,
    /// independent of which frontend renders the command. An interactive
    /// caller may save unless its project was admitted by API policy.
    pub fn for_session(session: &Session, non_interactive: bool) -> Self {
        if non_interactive {
            return Self::UNATTENDED;
        }
        Self {
            may_ask: true,
            may_save: !session
                .project()
                .is_some_and(|p| p.primary_binding().authority.is_policy_granted()),
        }
    }
}

/// How a launcher's recovery is worded and authorised.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct RecoveryContext {
    /// The command path remediation repeats (`["chat"]`, `["exec",
    /// "prompt"]`); empty when the launch has no re-runnable command.
    pub command: &'static [&'static str],
    /// The launch named its agent (`--agent`), so remediation repeats it.
    pub named_agent: bool,
    pub authority: RecoveryAuthority,
}

impl RecoveryContext {
    pub(crate) fn workflow(session: &Session, unattended: bool) -> Self {
        Self {
            command: &["exec", "workflow"],
            named_agent: false,
            authority: RecoveryAuthority::for_session(session, unattended),
        }
    }
}

/// A cooperative cancellation flag for blocking host-file work, set when
/// the invocation's token fires (the staging copy and inventory poll it).
pub(crate) struct CancelFlag {
    pub flag: Arc<AtomicBool>,
    watcher: Option<tokio::task::JoinHandle<()>>,
}

impl CancelFlag {
    pub(crate) fn linked(token: Option<&CancellationToken>) -> Self {
        let flag = Arc::new(AtomicBool::new(false));
        let watcher = token.map(|token| {
            if token.is_cancelled() {
                flag.store(true, Ordering::SeqCst);
            }
            let (token, flag) = (token.clone(), flag.clone());
            tokio::spawn(async move {
                token.cancelled().await;
                flag.store(true, Ordering::SeqCst);
            })
        });
        Self { flag, watcher }
    }
}

impl Drop for CancelFlag {
    fn drop(&mut self) {
        // A dropped launch future must also stop its outstanding blocking work.
        self.flag.store(true, Ordering::SeqCst);
        if let Some(watcher) = self.watcher.take() {
            watcher.abort();
        }
    }
}

/// One recovery: the failed launch's agent and session, the invocation's
/// decisions and the caller's authority.
pub struct HostSettingsRecovery<'a> {
    pub engines: &'a Engines,
    pub session: &'a Session,
    pub agent: &'a AgentName,
    pub definition: Arc<AgentDefinition>,
    pub decisions: &'a HostSettingsDecisions,
    pub context: RecoveryContext,
    pub cancel: Option<&'a CancellationToken>,
    /// This failure follows a retry the person chose in this same launch:
    /// the overview says the retry was refused too.
    pub after_retry: bool,
}

/// The flow's working state between questions.
struct State {
    failure: HostSettingsBudgetExceeded,
    /// The configuration-resolved policy, before any adjustment.
    base: HostCopyPolicy,
    pending: HostCopyAdjustment,
    /// Root measurements, including lower bounds returned after interruption.
    measured: BTreeMap<String, SizeInventory>,
    notice: Option<UserMessage>,
}

impl HostSettingsRecovery<'_> {
    fn roots(&self) -> Vec<String> {
        self.definition.host_settings_roots()
    }

    fn check_cancelled(&self) -> Result<(), CommandError> {
        if self.cancel.is_some_and(CancellationToken::is_cancelled) {
            return Err(CommandError::Aborted);
        }
        Ok(())
    }

    // The command borrows its frontend throughout recovery. Hand the Tokio
    // worker back to the runtime while the synchronous terminal or relay waits.
    fn ask(&self, frontend: &mut dyn LaunchReports, stage: &Stage) -> Result<Answer, CommandError> {
        self.check_cancelled()?;
        let answer = tokio::task::block_in_place(|| frontend.ask_host_settings_recovery(stage))?;
        self.check_cancelled()?;
        Ok(answer)
    }

    /// Validate the selected custom roots before preparation. All callers
    /// await the blocking reader and use the same typed failure boundary.
    pub(crate) async fn preflight(
        &self,
        policy: Arc<HostCopyPolicy>,
    ) -> Result<Option<Box<HostSettingsBudgetExceeded>>, CommandError> {
        use crate::engine::error::EngineError;
        self.check_cancelled()?;
        if !self.definition.is_custom() {
            return Ok(None);
        }
        let flag = CancelFlag::linked(self.cancel);
        let cancelled = flag.flag.clone();
        let overlay = self.engines.overlay_engine.clone();
        let session = self.session.clone();
        let definition = self.definition.clone();
        let checked = super::off_executor(move || {
            Ok(overlay.preflight_custom_host_settings(
                session.env(),
                &definition,
                session.project_membership().is_some(),
                &policy,
                &cancelled,
            ))
        })
        .await?;
        self.check_cancelled()?;
        match checked {
            Ok(()) => Ok(None),
            Err(EngineError::HostSettingsBudget(report)) => Ok(Some(report)),
            Err(EngineError::HostSettingsCopyCancelled) => Err(CommandError::Aborted),
            Err(error) => Err(error.into()),
        }
    }

    /// Drive the flow for `failure`. A successful answer supplies the retry policy.
    /// `Err(CommandError::Aborted)` on cancel or dismissal;
    /// `Err(CommandError::HostSettingsBudget)` when nobody can be asked.
    pub async fn resolve(
        &self,
        failure: HostSettingsBudgetExceeded,
        frontend: &mut dyn LaunchReports,
    ) -> Result<Arc<HostCopyPolicy>, CommandError> {
        self.check_cancelled()?;
        if !self.context.authority.may_ask {
            return Err(self.unattended(failure).await);
        }
        // Parallel steps share one terminal. A sibling may have resolved
        // this same failure while we waited. Reuse only an approved change.
        let _interview = match self.cancel {
            Some(token) => tokio::select! {
                biased;
                _ = token.cancelled() => return Err(CommandError::Aborted),
                lock = self.decisions.interview.lock() => lock,
            },
            None => self.decisions.interview.lock().await,
        };
        let pending = self.decisions.adjustment(self.agent);
        if pending.is_some() {
            let current = self.retry()?;
            if *current != failure.policy {
                return Ok(current);
            }
        }
        let base = (*self.engines.overlay_engine.host_copy_policy(
            &self.session.effective_config(),
            self.agent,
            &self.definition,
        )?)
        .clone();
        let mut state = State {
            pending: pending.unwrap_or_default(),
            failure,
            base,
            measured: BTreeMap::new(),
            notice: self
                .after_retry
                .then(|| message(MessageLevel::Warning, prompts::RETRY_REFUSED)),
        };
        loop {
            self.check_cancelled()?;
            let overview = self.overview(&mut state);
            let unavailable: Vec<OverviewAction> =
                overview.unavailable.iter().map(|(a, _)| *a).collect();
            let answer = self.ask(frontend, &Stage::Overview(Box::new(overview)))?;
            let action = match answer {
                Answer::Unavailable => return Err(self.unattended(state.failure).await),
                Answer::Overview(action) => action,
                // A wrong answer for the stage is its dismissal.
                _ => OverviewAction::Cancel,
            };
            if unavailable.contains(&action) {
                state.notice = Some(message(
                    MessageLevel::Warning,
                    "That choice is not available now.",
                ));
                continue;
            }
            match action {
                OverviewAction::ShowSizes => self.sizes(&mut state, frontend).await?,
                OverviewAction::ChangeLimits => self.limits(&mut state, frontend)?,
                OverviewAction::ChooseExclusions => self.exclusions(&mut state, frontend)?,
                OverviewAction::RetryOnce => {
                    self.decisions.record(self.agent, state.pending.clone());
                    return self.retry();
                }
                OverviewAction::SaveAndRetry => {
                    if self.save(&mut state, frontend).await? {
                        return self.retry();
                    }
                }
                OverviewAction::RetryUnchanged => return self.retry(),
                OverviewAction::Cancel => return Err(CommandError::Aborted),
            }
        }
    }

    fn retry(&self) -> Result<Arc<HostCopyPolicy>, CommandError> {
        self.decisions
            .policy_for(self.engines, self.session, self.agent, &self.definition)
    }

    /// The policy the pending changes would give. Always valid: every
    /// change is validated before it becomes pending.
    fn effective(&self, state: &State) -> HostCopyPolicy {
        state
            .base
            .adjusted(&state.pending, &self.roots())
            .unwrap_or_else(|_| state.base.clone())
    }

    fn overview(&self, state: &mut State) -> crate::data::host_settings_recovery::RecoveryOverview {
        let mut unavailable = Vec::new();
        if state.pending.is_empty() {
            unavailable.push((
                OverviewAction::RetryOnce,
                prompts::NO_PENDING_CHANGES.into(),
            ));
            unavailable.push((
                OverviewAction::SaveAndRetry,
                prompts::NO_PENDING_CHANGES.into(),
            ));
        } else if !self.context.authority.may_save {
            unavailable.push((
                OverviewAction::SaveAndRetry,
                prompts::SAVE_NOT_PERMITTED.into(),
            ));
        } else if !self.save_scopes_available(state) {
            unavailable.push((OverviewAction::SaveAndRetry, prompts::NO_SAVE_SCOPE.into()));
        }
        let roots = self.root_usage(state);
        let estimate = self.estimate(state);
        prompts::host_settings_overview(prompts::OverviewInput {
            failure: &state.failure,
            policy: &state.failure.policy,
            configured: &state.base,
            root_count: self.roots().len(),
            roots,
            pending: &state.pending,
            estimate,
            unavailable,
            notice: state.notice.take(),
        })
    }

    fn save_scopes_available(&self, state: &State) -> bool {
        HostCopySavePlan::scopes(
            &self.session.effective_config(),
            Some(self.session.git_root()),
            self.agent.as_str(),
            &state.pending,
        )
        .is_ok_and(|scopes| !scopes.is_empty())
    }

    /// Each settings root: measured when a complete inventory exists,
    /// otherwise what the failed copy counted (a lower bound).
    fn root_usage(&self, state: &State) -> Vec<RootUsage> {
        let mut roots = vec![];
        for root in self.roots() {
            if let Some(inventory) = state.measured.get(&root) {
                roots.push(RootUsage {
                    root,
                    bytes: if inventory.complete {
                        inventory.total_bytes
                    } else {
                        inventory.total_bytes.max(state.failure.observed_bytes)
                    },
                    entries: if inventory.complete {
                        inventory.total_entries
                    } else {
                        inventory.total_entries.max(state.failure.observed_entries)
                    },
                    complete: inventory.complete,
                });
            } else if root == state.failure.root {
                roots.push(RootUsage {
                    root,
                    bytes: state.failure.observed_bytes,
                    entries: state.failure.observed_entries,
                    complete: false,
                });
            }
        }
        roots
    }

    /// The failing root's size under the pending exclusions, when a complete
    /// inventory of it covers every newly left-out path.
    fn estimate(&self, state: &State) -> Option<RootUsage> {
        let inventory = state
            .measured
            .get(&state.failure.root)
            .filter(|i| i.complete)?;
        // This measurement used the failed attempt's selection. Restoring
        // anything it left out makes a complete projection impossible: those
        // entries were never visited, so their contribution is unknown.
        let proposed = self.effective(state);
        if state.failure.policy.exclude().value.iter().any(|path| {
            path.is_within(Path::new(&state.failure.root)) && !proposed.excludes(path.as_path())
        }) {
            return None;
        }
        let root = Path::new(&state.failure.root);
        let mut bytes = inventory.total_bytes;
        let mut entries = inventory.total_entries;
        let mut subtracted = vec![false; inventory.rows.len()];
        for path in state.pending.exclude.iter().flatten() {
            if !path.is_within(root) || state.failure.policy.excludes(path.as_path()) {
                continue;
            }
            let mut matched = false;
            for (index, row) in inventory.rows.iter().enumerate() {
                if path.covers(Path::new(&row.path)) {
                    matched = true;
                    if !subtracted[index] {
                        subtracted[index] = true;
                        bytes = bytes.saturating_sub(row.bytes);
                        entries = entries.saturating_sub(row.entries);
                    }
                }
            }
            // Deeper than the measured rows (or among omitted rows): unknown.
            if !matched {
                return None;
            }
        }
        Some(RootUsage {
            root: state.failure.root.clone(),
            bytes,
            entries,
            complete: true,
        })
    }

    // ── Sizes ────────────────────────────────────────────────────────────

    async fn sizes(
        &self,
        state: &mut State,
        frontend: &mut dyn LaunchReports,
    ) -> Result<(), CommandError> {
        let roots = self.roots();
        let mut level = PathBuf::from(&state.failure.root);
        let mut notice: Option<String> = None;
        loop {
            let review = prompts::host_settings_measuring(&level.to_string_lossy());
            frontend.write_message(message(MessageLevel::Info, &review.title));
            let inventory = match self
                .inventory(
                    &state.failure.policy,
                    &level,
                    InventoryBounds::INTERACTIVE,
                    Some((frontend, review)),
                )
                .await
            {
                Ok(inventory) => inventory,
                Err(CommandError::Aborted) => return Err(CommandError::Aborted),
                Err(reason) => {
                    notice = Some(format!("Sizes could not be measured: {reason}"));
                    empty_inventory(&level)
                }
            };
            self.check_cancelled()?;
            let level_text = level.to_string_lossy().into_owned();
            if roots.contains(&level_text) {
                state.measured.insert(level_text.clone(), inventory.clone());
            }
            if inventory.stopped == Some(InventoryStop::Cancelled) {
                let gathered = RootUsage {
                    root: level_text,
                    bytes: inventory.total_bytes,
                    entries: inventory.total_entries,
                    complete: false,
                };
                state.notice = Some(message(
                    MessageLevel::Info,
                    &format!(
                        "Stopped measuring {}. Counted {}.",
                        display_path(&gathered.root),
                        prompts::usage_text(&gathered)
                    ),
                ));
                return Ok(());
            }
            let can_go_up = !roots.contains(&level_text);
            loop {
                self.check_cancelled()?;
                let proposed = proposed_rows(&inventory, &state.pending);
                let view = prompts::host_settings_sizes(
                    &inventory,
                    &proposed,
                    can_go_up,
                    notice.as_deref(),
                );
                notice = None;
                let open_rows = view.open_rows.clone();
                match self.ask(frontend, &Stage::Sizes(view))? {
                    Answer::Sizes(SizesAction::Open(index)) => match inventory.rows.get(index) {
                        Some(row) if open_rows.contains(&index) => {
                            level = PathBuf::from(&row.path);
                            break;
                        }
                        Some(_) => notice = Some("Only a folder can be opened.".into()),
                        None => notice = Some("There is no such row.".into()),
                    },
                    Answer::Sizes(SizesAction::ToggleExclude(index)) => {
                        match inventory.rows.get(index) {
                            Some(row) => {
                                if let Err(reason) = self.toggle(state, &row.path) {
                                    notice = Some(reason);
                                }
                            }
                            None => notice = Some("There is no such row.".into()),
                        }
                    }
                    Answer::Sizes(SizesAction::Up) if can_go_up => {
                        level.pop();
                        break;
                    }
                    Answer::Sizes(SizesAction::Up) => {
                        notice = Some("This is the top of the settings folder.".into())
                    }
                    // Done, a dismissal or a wrong answer: back to the overview.
                    _ => return Ok(()),
                }
            }
        }
    }

    /// Add `path` to the proposed exclusions, or take it out again.
    fn toggle(&self, state: &mut State, path: &str) -> Result<(), String> {
        let entry = HostExcludePath::parse(path).map_err(|e| e.to_string())?;
        let mut list = self.exclusion_list(state);
        if let Some(position) = list.iter().position(|p| *p == entry) {
            list.remove(position);
        } else {
            add_exclusion(&mut list, entry)?;
        }
        self.set_exclusions(state, list)
    }

    /// The list being edited: the pending one, or the effective one.
    fn exclusion_list(&self, state: &State) -> Vec<HostExcludePath> {
        state
            .pending
            .exclude
            .clone()
            .unwrap_or_else(|| state.base.exclude().value.clone())
    }

    fn set_exclusions(&self, state: &mut State, list: Vec<HostExcludePath>) -> Result<(), String> {
        let mut candidate = state.pending.clone();
        candidate.exclude = (list != state.base.exclude().value).then_some(list);
        state
            .base
            .adjusted(&candidate, &self.roots())
            .map_err(|e| e.to_string())?;
        state.pending = candidate;
        Ok(())
    }

    // ── Limits ───────────────────────────────────────────────────────────

    fn limits(
        &self,
        state: &mut State,
        frontend: &mut dyn LaunchReports,
    ) -> Result<(), CommandError> {
        for dimension in [BudgetDimension::Bytes, BudgetDimension::Entries] {
            let mut rejected: Option<RejectedInput> = None;
            loop {
                let effective = self.effective(state);
                let current = match dimension {
                    BudgetDimension::Bytes => effective.max_bytes().clone(),
                    BudgetDimension::Entries => effective.max_entries().clone(),
                };
                let (suggestion, provisional) = self.suggestion(state, dimension, current.value);
                let question = prompts::host_settings_limit(
                    dimension,
                    &current,
                    suggestion,
                    provisional,
                    rejected.take(),
                );
                let text = match self.ask(frontend, &Stage::Limit(question))? {
                    Answer::Limit(Some(text)) => text,
                    // An empty submission resolves to the prompt default. Esc goes back.
                    Answer::Limit(None) => return Ok(()),
                    _ => return Ok(()),
                };
                match parse_limit(dimension, &text) {
                    Ok(value) => {
                        if value != current.value {
                            let config = match dimension {
                                BudgetDimension::Bytes => state.base.max_bytes().value,
                                BudgetDimension::Entries => state.base.max_entries().value,
                            };
                            let chosen = (value != config).then_some(value);
                            match dimension {
                                BudgetDimension::Bytes => state.pending.max_bytes = chosen,
                                BudgetDimension::Entries => state.pending.max_entries = chosen,
                            }
                        }
                        break;
                    }
                    Err(reason) => rejected = Some(RejectedInput { text, reason }),
                }
            }
        }
        Ok(())
    }

    /// A finite suggestion above `current`: from a complete measurement of
    /// the failing root, its size plus headroom; otherwise provisional.
    fn suggestion(&self, state: &State, dimension: BudgetDimension, current: u64) -> (u64, bool) {
        let measured = state
            .measured
            .get(&state.failure.root)
            .filter(|i| i.complete);
        let (bytes, entries, complete) = match measured {
            Some(inventory) => (inventory.total_bytes, inventory.total_entries, true),
            None => (
                state.failure.observed_bytes,
                state.failure.observed_entries,
                false,
            ),
        };
        let observed = match dimension {
            BudgetDimension::Bytes => bytes,
            BudgetDimension::Entries => entries,
        };
        // The limit that was not exceeded: keep it unless a complete
        // measurement shows it would be next. Suggesting a raise of a limit
        // that was never reached only adds risk and confusion.
        if dimension != state.failure.dimension && (!complete || observed <= current) {
            return (current, false);
        }
        match dimension {
            BudgetDimension::Bytes => (suggested_bytes(bytes, complete, current), !complete),
            BudgetDimension::Entries => (suggested_entries(entries, complete, current), !complete),
        }
    }

    // ── Exclusions ───────────────────────────────────────────────────────

    fn exclusions(
        &self,
        state: &mut State,
        frontend: &mut dyn LaunchReports,
    ) -> Result<(), CommandError> {
        loop {
            let list = self.exclusion_list(state);
            let base = state.base.exclude();
            let entries = list
                .iter()
                .map(|path| {
                    let inherited = base.value.contains(path);
                    ExclusionEntry {
                        path: path.as_str().to_owned(),
                        origin: if inherited {
                            base.source
                        } else {
                            PolicySource::ThisLaunch
                        },
                        proposed: !inherited,
                    }
                })
                .collect();
            let view = prompts::host_settings_exclusions(
                self.agent.as_str(),
                entries,
                self.estimate(state),
            );
            match self.ask(frontend, &Stage::Exclusions(view))? {
                Answer::Exclusions(ExclusionsAction::Add) => self.add_path(state, frontend)?,
                Answer::Exclusions(ExclusionsAction::Remove(index)) if index < list.len() => {
                    let mut list = list;
                    list.remove(index);
                    if let Err(reason) = self.set_exclusions(state, list) {
                        state.notice = Some(message(MessageLevel::Error, &reason));
                    }
                }
                Answer::Exclusions(ExclusionsAction::Remove(_)) => {}
                _ => return Ok(()),
            }
        }
    }

    fn add_path(
        &self,
        state: &mut State,
        frontend: &mut dyn LaunchReports,
    ) -> Result<(), CommandError> {
        let roots = self.roots();
        let mut rejected = None;
        loop {
            let (prompt, rejected_now) =
                prompts::host_settings_exclude_path(&roots, rejected.take());
            let text = match self.ask(frontend, &Stage::ExcludePath(prompt, rejected_now))? {
                Answer::ExcludePath(Some(text)) => text,
                _ => return Ok(()),
            };
            // Accept the path as the views show it: `~/` in front and `/`
            // after a folder are the display form of the same literal path.
            let typed = text.trim();
            let typed = typed.strip_prefix("~/").unwrap_or(typed);
            let typed = typed.strip_suffix('/').unwrap_or(typed);
            let result = HostExcludePath::parse(typed)
                .map_err(|e| prompts::exclusion_input_problem(&e))
                .and_then(|entry| {
                    if !roots.iter().any(|root| {
                        HostExcludePath::parse(root).is_ok_and(|r| r.covers(entry.as_path()))
                    }) {
                        let shown: Vec<String> =
                            roots.iter().map(|root| display_path(root)).collect();
                        return Err(format!(
                            "it is not inside {}; only paths there are copied",
                            shown.join(" or ")
                        ));
                    }
                    let mut list = self.exclusion_list(state);
                    if list.contains(&entry) {
                        return Err("it is already in the list".to_string());
                    }
                    add_exclusion(&mut list, entry)?;
                    self.set_exclusions(state, list)
                });
            match result {
                Ok(()) => return Ok(()),
                Err(reason) => rejected = Some(RejectedInput { text, reason }),
            }
        }
    }

    // ── Save ─────────────────────────────────────────────────────────────

    /// The save question, review and write. `Ok(true)` when saved (the
    /// pending change is then this launch's too); `Ok(false)` back to the
    /// overview, with a notice when something failed.
    async fn save(
        &self,
        state: &mut State,
        frontend: &mut dyn LaunchReports,
    ) -> Result<bool, CommandError> {
        let config = self.session.effective_config();
        let git_root = Some(self.session.git_root());
        let agent = self.agent.as_str();
        let options = match HostCopySavePlan::scopes(&config, git_root, agent, &state.pending) {
            Ok(options) if !options.is_empty() => options,
            Ok(_) => {
                state.notice = Some(message(MessageLevel::Warning, prompts::NO_SAVE_SCOPE));
                return Ok(false);
            }
            Err(error) => {
                state.notice = Some(message(
                    MessageLevel::Error,
                    &format!("Nothing was saved: {error}"),
                ));
                return Ok(false);
            }
        };
        let scope = match self.ask(
            frontend,
            &Stage::SaveScope(prompts::host_settings_save_scope(agent, &options)),
        )? {
            Answer::SaveScope(Some(scope)) => scope,
            _ => {
                state.notice = Some(message(MessageLevel::Info, prompts::NOTHING_SAVED));
                return Ok(false);
            }
        };
        let root = self.session.git_root().to_owned();
        let agent_name = agent.to_owned();
        let pending = state.pending.clone();
        let plan = match super::off_executor(move || {
            Ok(HostCopySavePlan::prepare(
                &config,
                Some(&root),
                &agent_name,
                &pending,
                scope,
            ))
        })
        .await?
        {
            Ok(plan) => plan,
            Err(error) => {
                let text = format!("Nothing was saved: {error}");
                frontend.write_message(message(MessageLevel::Error, &text));
                state.notice = Some(message(MessageLevel::Error, &text));
                return Ok(false);
            }
        };
        match self.ask(
            frontend,
            &Stage::SaveConfirm(prompts::host_settings_save_confirm(&plan.preview)),
        )? {
            Answer::SaveConfirm(true) => {}
            _ => {
                state.notice = Some(message(MessageLevel::Info, prompts::NOTHING_SAVED));
                return Ok(false);
            }
        }
        let path = plan.preview.path.display().to_string();
        let masked_by = plan.preview.masked_by.clone();
        self.check_cancelled()?;
        let token = self.cancel.cloned();
        match super::off_executor(move || {
            if token.is_some_and(|t| t.is_cancelled()) {
                return Err(CommandError::Aborted);
            }
            Ok(plan.apply())
        })
        .await?
        {
            Ok(()) => {
                frontend.write_message(message(
                    MessageLevel::Success,
                    &format!("Saved {agent}'s host-settings copy settings to {path}."),
                ));
                if let Some(layer) = masked_by.iter().map(|(_, l)| *l).max() {
                    frontend.write_message(message(
                        MessageLevel::Warning,
                        &format!(
                            "The {} config sets the same keys and takes precedence on later launches; this launch uses the values you chose.",
                            layer.as_str()
                        ),
                    ));
                }
                self.decisions.record(self.agent, state.pending.clone());
                Ok(true)
            }
            Err(error) => {
                let text =
                    format!("Could not save to {path}: {error}. Nothing was saved; you can still retry once with these changes.");
                frontend.write_message(message(MessageLevel::Error, &text));
                state.notice = Some(message(MessageLevel::Error, &text));
                Ok(false)
            }
        }
    }

    // ── Inventory and the unattended refusal ─────────────────────────────

    /// A metadata-only measurement of `level`, off the executor.
    async fn inventory(
        &self,
        policy: &HostCopyPolicy,
        level: &Path,
        bounds: InventoryBounds,
        progress: Option<(&mut dyn LaunchReports, crate::data::dialog::ReviewRequest)>,
    ) -> Result<SizeInventory, CommandError> {
        let cancel = CancelFlag::linked(self.cancel);
        let flag = cancel.flag.clone();
        let overlay = self.engines.overlay_engine.clone();
        let env = self.session.env().clone();
        let definition = self.definition.clone();
        let project = self.session.project_membership().is_some();
        let (policy, level) = (policy.clone(), level.to_path_buf());
        let (lifetime, running) = tokio::sync::watch::channel(());
        let mut job = tokio::task::spawn_blocking(move || {
            let _lifetime = lifetime;
            overlay.host_settings_inventory(crate::engine::overlay::HostSettingsInventory {
                env: &env,
                definition: &definition,
                project,
                policy: &policy,
                level: &level,
                bounds,
                cancelled: &flag,
            })
        });

        // Fast scans need no modal. A slow one is dismissible independently
        // of the launch. Always await the reader so a retry cannot overlap it.
        let mut interrupted = false;
        let result = if let Some((frontend, review)) = progress {
            match tokio::time::timeout(std::time::Duration::from_millis(300), &mut job).await {
                Ok(result) => result,
                Err(_) => {
                    let answer = self.ask(
                        frontend,
                        &Stage::Measuring {
                            review,
                            running: running.clone(),
                        },
                    );
                    // The sender drops before the join handle becomes ready.
                    // An auto-closed review is a completed measurement.
                    interrupted = matches!(answer, Ok(Answer::StopMeasuring))
                        && running.has_changed().is_ok();
                    if interrupted || answer.is_err() {
                        cancel.flag.store(true, Ordering::SeqCst);
                    }
                    let result = job.await;
                    answer?;
                    result
                }
            }
        } else {
            job.await
        };
        let mut inventory = result.map_err(|e| CommandError::Other(e.to_string()))??;
        if interrupted {
            inventory.complete = false;
            inventory.stopped = Some(InventoryStop::Cancelled);
        }
        Ok(inventory)
    }

    /// The refusal for a launch nobody can decide about, with a bounded
    /// inventory of the failing root when one can be taken.
    pub(crate) async fn unattended(&self, failure: HostSettingsBudgetExceeded) -> CommandError {
        if let Err(cancelled) = self.check_cancelled() {
            return cancelled;
        }
        let inventory = self
            .inventory(
                &failure.policy,
                Path::new(&failure.root),
                InventoryBounds::UNATTENDED,
                None,
            )
            .await
            .ok();
        if let Err(cancelled) = self.check_cancelled() {
            return cancelled;
        }
        CommandError::HostSettingsBudget(Box::new(budget_failure(
            &self.context,
            &self.definition,
            failure,
            inventory,
        )))
    }
}

/// The unattended refusal: the cli.md sentence, the report, the inventory
/// and remediation generated from the command path and agent alone.
pub(crate) fn budget_failure(
    context: &RecoveryContext,
    definition: &AgentDefinition,
    report: HostSettingsBudgetExceeded,
    inventory: Option<SizeInventory>,
) -> HostSettingsBudgetFailure {
    let (remediation, advice) = remediation(context, &report, inventory.as_ref());
    let mut message = format!(
        "{} awman copies the selected settings into each session and refuses a partial copy. {advice}",
        prompts::host_settings_failure_sentence(&report),
    );
    message.push_str(&format!(
        " Counting stopped at {} (context only; not necessarily what uses the space).",
        display_path(&report.crossing_path)
    ));
    if let Some(planning) = prompts::host_settings_disk_budget(
        definition.host_settings_roots().len(),
        report.policy.max_bytes().value,
    ) {
        message.push(' ');
        message.push_str(&planning);
    }
    if matches!(definition.origin, AgentOrigin::Custom { .. }) && definition.host_settings.is_none()
    {
        message.push_str(" Or list only the files the agent needs in settings.host_paths.");
    }
    HostSettingsBudgetFailure {
        message,
        report,
        inventory,
        remediation,
    }
}

fn suggestion(observed: u64, complete: bool, current: u64, quantum: u64, cap: u64) -> u64 {
    let value = if complete {
        observed
            .saturating_add(observed.div_ceil(4))
            .div_ceil(quantum)
            .saturating_mul(quantum)
    } else {
        current.saturating_mul(2)
    };
    let floor = if complete {
        current
            .saturating_add(1)
            .div_ceil(quantum)
            .saturating_mul(quantum)
    } else {
        current.saturating_add(1)
    };
    value.max(floor).min(cap)
}
fn suggested_bytes(observed: u64, complete: bool, current: u64) -> u64 {
    suggestion(
        observed,
        complete,
        current,
        64 * 1024 * 1024,
        HostCopyPolicy::MAX_BYTES,
    )
}
fn suggested_entries(observed: u64, complete: bool, current: u64) -> u64 {
    suggestion(
        observed,
        complete,
        current,
        1000,
        HostCopyPolicy::MAX_ENTRIES,
    )
}

/// The key segment and value of a larger limit for the exceeded budget.
fn limit_suggestion(
    report: &HostSettingsBudgetExceeded,
    inventory: Option<&SizeInventory>,
) -> (&'static str, String) {
    let complete = inventory.filter(|i| i.complete && i.path == report.root);
    match report.dimension {
        BudgetDimension::Bytes => {
            let bytes = match complete {
                Some(i) => suggested_bytes(i.total_bytes, true, report.limit),
                None => suggested_bytes(report.observed_bytes, false, report.limit),
            };
            ("maxBytes", prompts::limit_spelling(bytes))
        }
        BudgetDimension::Entries => {
            let entries = match complete {
                Some(i) => suggested_entries(i.total_entries, true, report.limit),
                None => suggested_entries(report.observed_entries, false, report.limit),
            };
            ("maxEntries", entries.to_string())
        }
    }
}

/// One decision supplies both the human advice and the structured argv.
/// A full exclusion list must be reviewed as a whole, never truncated.
fn remediation(
    context: &RecoveryContext,
    report: &HostSettingsBudgetExceeded,
    inventory: Option<&SizeInventory>,
) -> (HostSettingsRemediation, String) {
    let prefix = format!("agents.hostSettings.overrides.{}", report.agent);
    let excluded = &report.policy.exclude().value;
    let exclude_key = format!("{prefix}.exclude");
    let exclude_value = if excluded.len() >= HostExcludePath::MAX_ENTRIES {
        "<reviewed-list>".to_string()
    } else {
        excluded
            .iter()
            .map(HostExcludePath::as_str)
            .chain(["<path>"])
            .collect::<Vec<_>>()
            .join(",")
    };
    let exclude = format!("{exclude_key}={exclude_value}");
    let rerun = |assignment: String| -> Vec<String> {
        if context.command.is_empty() {
            return Vec::new();
        }
        let mut argv = vec!["awman".to_string()];
        argv.extend(context.command.iter().map(|part| part.to_string()));
        if context.named_agent {
            argv.push("--agent".into());
            argv.push(report.agent.clone());
        }
        argv.push("--set".into());
        argv.push(assignment);
        argv
    };
    let (raise_limit, key, value, advice) = if report.limit >= report.dimension.maximum() {
        let advice = format!("This limit is already at its maximum. Reduce the source or review the exclusion list with `--set {exclude}`. Use `awman config set` to save the list.");
        (vec![], exclude_key, exclude_value, advice)
    } else {
        let (limit_key, suggested) = limit_suggestion(report, inventory);
        let key = format!("{prefix}.{limit_key}");
        let raise = format!("{key}={suggested}");
        let advice = format!("Raise the limit for this agent with `--set {raise}`, or leave a path out with `--set {exclude}`. The command `awman config set` saves either.");
        (rerun(raise), key, suggested, advice)
    };
    (
        HostSettingsRemediation {
            raise_limit,
            exclude: rerun(exclude),
            save: vec!["awman".into(), "config".into(), "set".into(), key, value],
        },
        advice,
    )
}

/// Add `entry`, replacing entries inside it; refused when an entry already
/// contains it.
fn add_exclusion(list: &mut Vec<HostExcludePath>, entry: HostExcludePath) -> Result<(), String> {
    if let Some(outer) = list.iter().find(|p| p.covers(entry.as_path())) {
        return Err(format!(
            "it is already left out by {}",
            display_path(outer.as_str())
        ));
    }
    list.retain(|p| !entry.covers(p.as_path()));
    list.push(entry);
    Ok(())
}

/// Rows of `inventory` the pending exclusions leave out.
fn proposed_rows(inventory: &SizeInventory, pending: &HostCopyAdjustment) -> Vec<usize> {
    let Some(list) = &pending.exclude else {
        return Vec::new();
    };
    inventory
        .rows
        .iter()
        .enumerate()
        .filter(|(_, row)| list.iter().any(|p| p.covers(Path::new(&row.path))))
        .map(|(index, _)| index)
        .collect()
}

fn parse_limit(dimension: BudgetDimension, text: &str) -> Result<u64, String> {
    let text = text.trim();
    match dimension {
        BudgetDimension::Bytes => {
            let bytes = text.parse::<Size>()?.bytes();
            if !(HostCopyPolicy::MIN_BYTES..=HostCopyPolicy::MAX_BYTES).contains(&bytes) {
                return Err("the size limit must be between 1KiB and 64GiB".into());
            }
            Ok(bytes)
        }
        BudgetDimension::Entries => {
            let entries: u64 = text
                .replace([',', '_'], "")
                .parse()
                .map_err(|_| format!("{text:?} is not a whole number"))?;
            if !(HostCopyPolicy::MIN_ENTRIES..=HostCopyPolicy::MAX_ENTRIES).contains(&entries) {
                return Err("the entry limit must be between 1 and 1,000,000".into());
            }
            Ok(entries)
        }
    }
}

fn empty_inventory(level: &Path) -> SizeInventory {
    SizeInventory {
        path: level.to_string_lossy().into_owned(),
        rows: Vec::new(),
        rows_omitted: 0,
        largest_files: Vec::new(),
        total_bytes: 0,
        total_entries: 0,
        complete: false,
        stopped: Some(InventoryStop::Unreadable),
    }
}

fn message(level: MessageLevel, text: &str) -> UserMessage {
    UserMessage {
        level,
        text: text.to_owned(),
    }
}

/// What a successful retry changed, for the one `Info` line after it.
pub(crate) fn describe_adjustment(policy: &HostCopyPolicy) -> String {
    // Use the policy this copy actually used. A parallel step may already
    // have changed the invocation's adjustment for its own retry.
    let mut parts = Vec::new();
    if policy.max_bytes().source == PolicySource::ThisLaunch {
        parts.push(format!(
            "a {} size limit",
            prompts::limit_spelling(policy.max_bytes().value)
        ));
    }
    if policy.max_entries().source == PolicySource::ThisLaunch {
        parts.push(format!(
            "a {}-entry limit",
            prompts::thousands(policy.max_entries().value)
        ));
    }
    if policy.exclude().source == PolicySource::ThisLaunch {
        parts.push(format!(
            "{} left out",
            prompts::paths_text(policy.exclude().value.len())
        ));
    }
    if parts.is_empty() {
        "no changes".into()
    } else {
        parts.join(", ")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn report(dimension: BudgetDimension, exclude: Vec<&str>) -> HostSettingsBudgetExceeded {
        let policy = HostCopyPolicy::with_limits(
            "codex",
            128 << 20,
            5000,
            exclude
                .into_iter()
                .map(|p| HostExcludePath::parse(p).unwrap())
                .collect(),
        );
        HostSettingsBudgetExceeded {
            agent: "codex".into(),
            root: ".codex".into(),
            dimension,
            limit: match dimension {
                BudgetDimension::Bytes => 128 << 20,
                BudgetDimension::Entries => 5000,
            },
            limit_key: "agents.hostSettings.maxBytes".into(),
            limit_source: PolicySource::ThisLaunch,
            observed_bytes: (128 << 20) + 1,
            observed_entries: 10,
            observations_complete: false,
            crossing_path: ".codex/skills/x".into(),
            policy,
        }
    }

    #[test]
    fn remediation_repeats_the_command_and_agent_only() {
        let context = RecoveryContext {
            command: &["exec", "prompt"],
            named_agent: true,
            authority: RecoveryAuthority::UNATTENDED,
        };
        let (r, _) = remediation(&context, &report(BudgetDimension::Bytes, vec![]), None);
        assert_eq!(
            r.raise_limit,
            [
                "awman",
                "exec",
                "prompt",
                "--agent",
                "codex",
                "--set",
                "agents.hostSettings.overrides.codex.maxBytes=256MiB"
            ]
        );
        assert_eq!(
            r.exclude.last().unwrap(),
            "agents.hostSettings.overrides.codex.exclude=<path>"
        );
        assert_eq!(
            r.save,
            [
                "awman",
                "config",
                "set",
                "agents.hostSettings.overrides.codex.maxBytes",
                "256MiB"
            ]
        );
        // The effective list is kept: a set list replaces the lower one.
        let (kept, _) = remediation(
            &RecoveryContext {
                command: &["chat"],
                ..context
            },
            &report(BudgetDimension::Entries, vec![".codex/cache"]),
            None,
        );
        assert_eq!(
            kept.exclude,
            [
                "awman",
                "chat",
                "--agent",
                "codex",
                "--set",
                "agents.hostSettings.overrides.codex.exclude=.codex/cache,<path>"
            ]
        );
        assert_eq!(
            kept.raise_limit.last().unwrap(),
            "agents.hostSettings.overrides.codex.maxEntries=10000"
        );
        // Do not recommend a no-op raise, or append a 65th exclusion.
        let mut capped = report(BudgetDimension::Entries, vec![]);
        capped.limit = HostCopyPolicy::MAX_ENTRIES;
        capped.policy = HostCopyPolicy::with_limits(
            "codex",
            HostCopyPolicy::MAX_BYTES,
            capped.limit,
            (0..HostExcludePath::MAX_ENTRIES)
                .map(|n| HostExcludePath::parse(&format!(".codex/item{n}")).unwrap())
                .collect(),
        );
        let (commands, advice) = remediation(&context, &capped, None);
        assert!(commands.raise_limit.is_empty());
        assert!(advice.contains("already at its maximum"));
        assert!(commands
            .exclude
            .last()
            .unwrap()
            .ends_with("exclude=<reviewed-list>"));
        assert_eq!(commands.save.last().unwrap(), "<reviewed-list>");
        // No re-runnable command: only the config command is offered.
        let (none, _) = remediation(
            &RecoveryContext::default(),
            &report(BudgetDimension::Bytes, vec![]),
            None,
        );
        assert!(none.raise_limit.is_empty() && none.exclude.is_empty());
        assert!(!none.save.is_empty());
    }

    #[test]
    fn finite_limit_suggestions() {
        assert_eq!(
            suggested_bytes(33 * 1024 * 1024, true, 32 * 1024 * 1024),
            64 * 1024 * 1024
        );
        assert_eq!(suggested_entries(1001, true, 1000), 2000);
        assert_eq!(suggested_entries(1, false, 5000), 10000);
        assert_eq!(
            suggested_bytes(1, true, 128 * 1024 * 1024),
            192 * 1024 * 1024
        );
        assert_eq!(
            suggested_bytes(u64::MAX, true, u64::MAX),
            HostCopyPolicy::MAX_BYTES
        );
    }

    #[test]
    fn limits_parse_finite_values_only() {
        assert_eq!(
            parse_limit(BudgetDimension::Bytes, " 256MiB "),
            Ok(256 << 20)
        );
        assert!(parse_limit(BudgetDimension::Bytes, "128TiB").is_err());
        assert!(parse_limit(BudgetDimension::Bytes, "0KiB").is_err());
        assert!(parse_limit(BudgetDimension::Bytes, "lots").is_err());
        assert_eq!(parse_limit(BudgetDimension::Entries, "10,000"), Ok(10_000));
        assert!(parse_limit(BudgetDimension::Entries, "0").is_err());
        assert!(parse_limit(BudgetDimension::Entries, "2000000").is_err());
    }

    #[test]
    fn adding_an_exclusion_replaces_contained_entries_and_refuses_covered_ones() {
        let mut list = vec![HostExcludePath::parse(".codex/plugins/cache").unwrap()];
        add_exclusion(&mut list, HostExcludePath::parse(".codex/plugins").unwrap()).unwrap();
        assert_eq!(list, [HostExcludePath::parse(".codex/plugins").unwrap()]);
        let error = add_exclusion(
            &mut list,
            HostExcludePath::parse(".codex/plugins/x").unwrap(),
        )
        .unwrap_err();
        assert!(error.contains("~/.codex/plugins"), "{error}");
        // Component matching, not string prefixes.
        add_exclusion(&mut list, HostExcludePath::parse(".codex/plug").unwrap()).unwrap();
        assert_eq!(list.len(), 2);
    }

    #[test]
    fn the_refusal_names_the_limit_and_both_remedies() {
        let definition = crate::engine::agent::first_party::first_party("codex").unwrap();
        let failure = budget_failure(
            &RecoveryContext {
                command: &["chat"],
                named_agent: false,
                authority: RecoveryAuthority::UNATTENDED,
            },
            &definition,
            report(BudgetDimension::Bytes, vec![]),
            None,
        );
        assert!(failure.message.starts_with(
            "codex host settings (~/.codex) are larger than the 128MiB copy limit (agents.hostSettings.maxBytes, this_launch)."
        ), "{}", failure.message);
        assert!(failure
            .message
            .contains("`--set agents.hostSettings.overrides.codex.maxBytes=256MiB`"));
        assert!(failure
            .message
            .contains("`--set agents.hostSettings.overrides.codex.exclude=<path>`"));
        let error = CommandError::HostSettingsBudget(Box::new(failure));
        assert_eq!(
            (
                error.code(),
                error.exit_code(),
                error.stage(),
                error.http_status()
            ),
            ("host_settings_budget_exceeded", 2, "preflight", 409)
        );
        let details = error.details().unwrap();
        assert_eq!(details["dimension"], "bytes");
        assert_eq!(details["limit"], 128u64 << 20);
        assert_eq!(details["observations_complete"], false);
        assert_eq!(details["remediation"]["raise_limit"][1], "chat");
        assert_eq!(details["policy"]["max_bytes"], 128u64 << 20);
        assert_eq!(details["policy"]["exclude_source"], "this_launch");
        assert!(details.get("inventory").is_none());
    }

    #[test]
    fn describing_what_a_retry_changed() {
        let base = HostCopyPolicy::builtin_default("codex");
        assert_eq!(describe_adjustment(&base), "no changes");
        assert_eq!(
            describe_adjustment(
                &base
                    .adjusted(
                        &HostCopyAdjustment {
                            max_bytes: Some(256 << 20),
                            max_entries: None,
                            exclude: Some(vec![HostExcludePath::parse(".codex/cache").unwrap()]),
                        },
                        &[".codex".into()]
                    )
                    .unwrap()
            ),
            "a 256MiB size limit, 1 path left out"
        );
    }
}
