//! Attachment resolution (WI 0180 §8): an attach target resolves to one
//! pinned run and its execution owner, never to "whatever runs now".
//!
//! A run is reached through a [`RunResolver`]. The resolver is the only part
//! that knows where a target's runs come from: the daemon's command routes
//! ([`CommandRunResolver`], for `cmd_…` targets) or a scheduler's task store
//! (supplied by the caller for `task_…` targets). Everything after resolution
//! — terminal discovery, startup waiting, following leader → workflow
//! handoff, workflow publication and detach — is the same code for every
//! origin.
//!
//! Unreachable owners and missing authority are explicit failures
//! ([`ATTACH_OWNER_UNREACHABLE`]); attach never discovers arbitrary runtime
//! containers.

use async_trait::async_trait;
use serde::Serialize;
use std::sync::Arc;
use std::time::Duration;
use tokio_util::sync::CancellationToken;

use crate::command::error::CommandError;
use crate::data::config::env::EnvSnapshot;
use crate::data::ids::{RunId, TerminalId};
use crate::data::message::{MessageLevel, UserMessage};
use crate::data::terminal::{TerminalOwner, TerminalRecord, TerminalState};
use crate::data::wire::List;
use crate::data::workflow_state::WorkflowState;
use crate::engine::remote::local::LocalClient;
use crate::engine::remote::terminal_client::{TerminalClientOptions, TerminalStream};

/// Typed error code for a target whose execution owner cannot be reached.
pub const ATTACH_OWNER_UNREACHABLE: &str = "attach_owner_unreachable";

/// Shown while a pinned run has no open terminal yet.
pub const WAITING_FOR_TERMINAL: &str = "Waiting for agent terminal to start…";

/// Message for a workflow whose owner is a local awman process (builtin TUI
/// backend or a local CLI run): it has no listener and cannot be attached.
pub const LOCAL_OWNER_REASON: &str = "this workflow runs inside a local awman process; run the TUI with tui.backend=daemon to make its tabs attachable";

/// Where a resolved run executes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ExecutionOwner {
    /// Terminals owned by a daemon run or command (`TerminalOwner::{Run,
    /// Command, Lease}`): followed through terminal replay and the owner's
    /// published workflow state.
    Run(TerminalOwner),
    /// A tab of an engine instance (`TerminalOwner::Tab`).
    InstanceTab(crate::data::ids::TabId),
    /// A single non-workflow terminal (terminal-only attach).
    Terminal(TerminalId),
}

impl ExecutionOwner {
    pub fn of_terminal_owner(owner: &TerminalOwner) -> Self {
        match owner {
            TerminalOwner::Tab(tab) => Self::InstanceTab(tab.clone()),
            other => Self::Run(other.clone()),
        }
    }
}

/// The one run a viewer is pinned to. A viewer never moves to another run,
/// in particular never to a later scheduled run of the same task.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PinnedRun {
    /// Human label for messages (task or command name).
    pub label: String,
    /// The terminal owner every followed terminal must carry.
    pub owner: TerminalOwner,
    /// Run identity when the owner is a scheduled run.
    pub run_id: Option<RunId>,
    /// A tab can present a command whose terminals retain their original run owner.
    pub instance_tab: Option<(crate::data::ids::InstanceId, crate::data::ids::TabId)>,
}

impl PinnedRun {
    pub fn execution_owner(&self) -> ExecutionOwner {
        match &self.instance_tab {
            Some((_, tab)) => ExecutionOwner::InstanceTab(tab.clone()),
            None => ExecutionOwner::of_terminal_owner(&self.owner),
        }
    }
}

/// Resolves a target selector to a pinned run and reads that run.
///
/// Every read is for the pinned run only. `is_current` is checked before and
/// after each terminal read so a response that crossed a run replacement is
/// never published.
#[async_trait]
pub trait RunResolver: Send + Sync {
    /// Pin the run that is in progress for `selector` now.
    async fn pin(&self, selector: &str) -> Result<PinnedRun, ResolveError>;
    /// Whether `pin` is still the run in progress.
    async fn is_current(&self, pin: &PinnedRun) -> Result<bool, CommandError>;
    /// Terminals owned by exactly this run.
    async fn run_terminals(&self, pin: &PinnedRun) -> Result<Vec<TerminalRecord>, CommandError>;
    /// The run's published workflow state, `None` when it has none yet.
    async fn workflow_state(&self, pin: &PinnedRun) -> Result<Option<WorkflowState>, CommandError>;
    /// Open a viewer on one of the run's terminals.
    async fn open_terminal(
        &self,
        id: &TerminalId,
        options: &TerminalClientOptions,
        env: &EnvSnapshot,
    ) -> Result<TerminalStream, CommandError> {
        let paths = crate::data::fs::DataPaths::from_env(env)?;
        let endpoint = crate::engine::remote::local::discover(&paths.daemon())?
            .ok_or(CommandError::DaemonNotRunning)?;
        Ok(TerminalStream::connect_local(&endpoint.address, id, options).await?)
    }
}

/// Why a target could not be pinned.
#[derive(Debug)]
pub enum ResolveError {
    /// The target exists but has no run in progress.
    NotLive(String),
    Failed(CommandError),
}

impl From<CommandError> for ResolveError {
    fn from(error: CommandError) -> Self {
        Self::Failed(error)
    }
}

impl From<ResolveError> for CommandError {
    fn from(error: ResolveError) -> Self {
        match error {
            ResolveError::NotLive(message) => CommandError::Other(message),
            ResolveError::Failed(error) => error,
        }
    }
}

/// Inject a short policy in component tests; production uses the bounded
/// ten-second window and short checks below.
#[derive(Debug, Clone, Copy)]
pub struct AttachStartupPolicy {
    pub window: Duration,
    pub check_interval: Duration,
}

impl Default for AttachStartupPolicy {
    fn default() -> Self {
        Self {
            window: Duration::from_secs(10),
            check_interval: Duration::from_millis(100),
        }
    }
}

/// How a run viewer ended without the terminal's own exit.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum AttachEnd {
    Cancelled,
    RunCompleted,
    StartupTimedOut,
}

impl AttachEnd {
    pub fn message(self, policy: AttachStartupPolicy) -> String {
        match self {
            Self::Cancelled => "Attach session ended.".into(),
            Self::RunCompleted => "The run finished or was replaced; attach session ended.".into(),
            Self::StartupTimedOut => format!(
                "The agent terminal did not start within {} seconds. Try attaching again.",
                policy.window.as_secs_f64()
            ),
        }
    }
}

#[derive(Debug)]
pub enum RunTerminalResolution {
    Ready(Box<TerminalRecord>),
    End(AttachEnd),
}

/// The explicit selectors of one viewer. A container prefix is resolved once
/// against the run's known containers and then fixed, so a later terminal can
/// never silently move the viewer to another container.
#[derive(Debug, Clone, Default)]
pub struct TerminalSelector {
    pub step: Option<String>,
    pub container: Option<String>,
    container_resolved: bool,
}

impl TerminalSelector {
    pub fn new(step: Option<String>, container: Option<String>) -> Self {
        Self {
            step,
            container,
            container_resolved: false,
        }
    }

    /// Keep the pinned run's open terminals that match the selectors.
    pub fn select(
        &mut self,
        pin: &PinnedRun,
        mut records: Vec<TerminalRecord>,
    ) -> Result<Vec<TerminalRecord>, CommandError> {
        records.retain(|record| record.owner_id == pin.owner);
        if let Some(selector) = self.container.clone().filter(|_| !self.container_resolved) {
            let known: std::collections::BTreeSet<_> = records
                .iter()
                .filter_map(|r| r.source.as_ref()?.container.as_deref())
                .collect();
            if !known.is_empty() {
                let exact = known.contains(selector.as_str());
                let matches: Vec<_> = known
                    .iter()
                    .copied()
                    .filter(|id| {
                        if exact {
                            *id == selector
                        } else {
                            id.starts_with(selector.as_str())
                        }
                    })
                    .collect();
                if matches.len() != 1 {
                    return Err(CommandError::Other(format!(
                        "container {selector:?} is not an unambiguous running container for {:?}; legal containers: {}",
                        pin.label,
                        known.iter().copied().collect::<Vec<_>>().join(", ")
                    )));
                }
                self.container = Some(matches[0].to_string());
                self.container_resolved = true;
            }
        }
        let container_known = |r: &TerminalRecord| {
            r.source
                .as_ref()
                .and_then(|s| s.container.as_ref())
                .is_some()
        };
        records.retain(|record| {
            record.state == TerminalState::Open
                && self.step.as_deref().is_none_or(|step| {
                    record.source.as_ref().and_then(|s| s.step_name.as_deref()) == Some(step)
                })
                && match self.container.as_deref() {
                    None => true,
                    // An unresolved prefix waits for a terminal that reports
                    // its container; it never matches an unknown one.
                    Some(container) => {
                        container_known(record)
                            && record.source.as_ref().and_then(|s| s.container.as_deref())
                                == Some(container)
                    }
                }
        });
        Ok(records)
    }
}

/// Read the pinned run's terminals, refusing a response that crossed a run
/// replacement (`Ok(None)` = the run ended or was replaced).
pub async fn read_pinned_terminals(
    resolver: &dyn RunResolver,
    pin: &PinnedRun,
) -> Result<Option<Vec<TerminalRecord>>, CommandError> {
    if !resolver.is_current(pin).await? {
        return Ok(None);
    }
    let records = resolver.run_terminals(pin).await?;
    if !resolver.is_current(pin).await? {
        return Ok(None);
    }
    Ok(Some(records))
}

/// Pin the target's current run, then wait (bounded by `policy.window`) for
/// one open terminal matching the selectors. Only absence in a confirmed
/// running run is retried; there is no blocking picker.
pub async fn resolve_run_terminal(
    resolver: Arc<dyn RunResolver>,
    target: &str,
    selector: TerminalSelector,
    policy: AttachStartupPolicy,
    cancel: &CancellationToken,
    progress: &mut (dyn FnMut(UserMessage) + Send),
) -> Result<RunTerminalResolution, CommandError> {
    let mut selector = selector;
    let resolve = async {
        let pin = resolver.pin(target).await?;
        let deadline = tokio::time::Instant::now() + policy.window;
        let mut announced = false;
        loop {
            let check = async {
                let Some(records) = read_pinned_terminals(resolver.as_ref(), &pin).await? else {
                    return Ok(Some(RunTerminalResolution::End(AttachEnd::RunCompleted)));
                };
                Ok::<_, CommandError>(
                    selector
                        .select(&pin, records)?
                        .into_iter()
                        .next()
                        .map(|record| RunTerminalResolution::Ready(Box::new(record))),
                )
            };
            let snapshot = tokio::select! {
                biased;
                _ = cancel.cancelled() => return Ok(RunTerminalResolution::End(AttachEnd::Cancelled)),
                _ = tokio::time::sleep_until(deadline) => return Ok(RunTerminalResolution::End(AttachEnd::StartupTimedOut)),
                snapshot = check => snapshot?,
            };
            if let Some(resolution) = snapshot {
                return Ok(resolution);
            }
            if cancel.is_cancelled() {
                return Ok(RunTerminalResolution::End(AttachEnd::Cancelled));
            }
            if !announced {
                progress(UserMessage {
                    level: MessageLevel::Info,
                    text: WAITING_FOR_TERMINAL.into(),
                });
                announced = true;
            }
            tokio::select! {
                biased;
                _ = cancel.cancelled() => return Ok(RunTerminalResolution::End(AttachEnd::Cancelled)),
                _ = tokio::time::sleep_until(deadline) => return Ok(RunTerminalResolution::End(AttachEnd::StartupTimedOut)),
                _ = tokio::time::sleep(policy.check_interval) => {},
            }
        }
    };
    tokio::select! {
        biased;
        _ = cancel.cancelled() => Ok(RunTerminalResolution::End(AttachEnd::Cancelled)),
        result = resolve => result,
    }
}

/// The owner-unreachable failure with its typed code.
pub fn owner_unreachable(target: &str, reason: &str) -> CommandError {
    CommandError::Other(format!(
        "{ATTACH_OWNER_UNREACHABLE}: cannot attach to {target}: {reason}"
    ))
}

/// Runs of a daemon command (`cmd_…`): commands submitted through the API,
/// the queue or a worker push. The daemon's command routes are the owner's
/// publication: `GET /v1/worker/commands/{id}` for liveness and
/// `…/workflow` for workflow state; terminals are those it owns.
pub struct CommandRunResolver {
    client: LocalClient,
}

impl CommandRunResolver {
    pub fn new(client: LocalClient) -> Self {
        Self { client }
    }

    async fn status(&self, id: &str) -> Result<Option<String>, CommandError> {
        let response = self
            .client
            .send("GET", &format!("/v1/worker/commands/{id}"), None)
            .await?;
        if response.status == 404 {
            return Ok(None);
        }
        if response.status >= 400 {
            return Err(CommandError::Other(format!(
                "daemon returned HTTP {} resolving command",
                response.status
            )));
        }
        Ok(response.body["status"].as_str().map(str::to_owned))
    }
}

fn command_is_live(status: &str) -> bool {
    matches!(status, "queued" | "pending" | "running")
}

#[async_trait]
impl RunResolver for CommandRunResolver {
    async fn pin(&self, selector: &str) -> Result<PinnedRun, ResolveError> {
        let owner = TerminalOwner::parse(selector)
            .map_err(|error| CommandError::Other(error.to_string()))?;
        match self.status(selector).await? {
            // The daemon has terminals for commands it does not run itself
            // only when another owner published them; otherwise the command
            // lives in a local process.
            None => {
                let records = list_owner_terminals(&self.client, selector).await?;
                if records.is_empty() {
                    return Err(owner_unreachable(selector, LOCAL_OWNER_REASON).into());
                }
            }
            Some(status) if !command_is_live(&status) => {
                return Err(ResolveError::NotLive(format!(
                    "command {selector} is not running (status: {status})"
                )));
            }
            Some(_) => {}
        }
        Ok(PinnedRun {
            label: selector.to_owned(),
            owner,
            run_id: None,
            instance_tab: None,
        })
    }

    async fn is_current(&self, pin: &PinnedRun) -> Result<bool, CommandError> {
        Ok(match self.status(pin.owner.as_str()).await? {
            Some(status) => command_is_live(&status),
            // A published-terminal-only owner stays current while it has
            // an open terminal.
            None => list_owner_terminals(&self.client, pin.owner.as_str())
                .await?
                .iter()
                .any(|r| r.state == TerminalState::Open),
        })
    }

    async fn run_terminals(&self, pin: &PinnedRun) -> Result<Vec<TerminalRecord>, CommandError> {
        list_owner_terminals(&self.client, pin.owner.as_str()).await
    }

    async fn workflow_state(&self, pin: &PinnedRun) -> Result<Option<WorkflowState>, CommandError> {
        let response = self
            .client
            .send(
                "GET",
                &format!("/v1/worker/commands/{}/workflow", pin.owner.as_str()),
                None,
            )
            .await?;
        if response.status == 404 {
            return Ok(None);
        }
        if response.status >= 400 {
            return Err(CommandError::Other(format!(
                "daemon returned HTTP {} reading workflow state",
                response.status
            )));
        }
        serde_json::from_value(response.body)
            .map(Some)
            .map_err(|error| CommandError::Other(format!("invalid workflow state: {error}")))
    }
}

/// Every terminal the daemon lists for one owner id, across pages.
pub async fn list_owner_terminals(
    client: &LocalClient,
    owner_id: &str,
) -> Result<Vec<TerminalRecord>, CommandError> {
    let mut records = Vec::new();
    let mut cursor = None;
    loop {
        let mut path = format!("/v1/terminals?owner_id={owner_id}");
        if let Some(cursor) = &cursor {
            path.push_str(&format!("&cursor={cursor}"));
        }
        let response = client.send("GET", &path, None).await?;
        if response.status >= 400 {
            return Err(CommandError::Other(format!(
                "daemon returned HTTP {} resolving terminal",
                response.status
            )));
        }
        let page: List<TerminalRecord> = serde_json::from_value(response.body)
            .map_err(|error| CommandError::Other(format!("invalid terminal list: {error}")))?;
        records.extend(page.items);
        cursor = page.next_cursor;
        if cursor.is_none() {
            break;
        }
    }
    Ok(records)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::data::ids::{CommandId, TabId};

    fn record(owner: TerminalOwner, step: &str, container: Option<&str>) -> TerminalRecord {
        use crate::data::execution_event::{EventSource, EventSourcePhase};
        let mut source = EventSource::phase(EventSourcePhase::Leader);
        source.step_name = Some(step.into());
        source.container = container.map(str::to_owned);
        TerminalRecord {
            runtime: None,
            launch: None,
            credential_updates: None,
            automation: None,
            id: TerminalId::new(),
            owner_id: owner,
            feature: crate::data::daemon_state::FeatureName::Worker,
            source: Some(source),
            agent: "fixture".into(),
            model: None,
            attempt: 1,
            cols: 80,
            rows: 24,
            state: TerminalState::Open,
            exit_code: None,
            created_at: awman_time::Utc::now(),
            allow_remote_input: false,
        }
    }

    fn pin(owner: TerminalOwner) -> PinnedRun {
        PinnedRun {
            label: "demo".into(),
            owner,
            run_id: None,
            instance_tab: None,
        }
    }

    #[test]
    fn owner_kind_follows_the_terminal_owner() {
        let tab = TabId::new();
        assert_eq!(
            ExecutionOwner::of_terminal_owner(&TerminalOwner::Tab(tab.clone())),
            ExecutionOwner::InstanceTab(tab)
        );
        let cmd = TerminalOwner::Command(CommandId::new());
        assert_eq!(
            ExecutionOwner::of_terminal_owner(&cmd),
            ExecutionOwner::Run(cmd)
        );
    }

    #[test]
    fn selection_keeps_only_the_pinned_owner() {
        let mine = TerminalOwner::Command(CommandId::new());
        let other = TerminalOwner::Command(CommandId::new());
        let records = vec![
            record(other, "build", None),
            record(mine.clone(), "build", None),
        ];
        let selected = TerminalSelector::default()
            .select(&pin(mine.clone()), records)
            .unwrap();
        assert_eq!(selected.len(), 1);
        assert_eq!(selected[0].owner_id, mine);
    }

    #[test]
    fn a_container_prefix_is_fixed_once_resolved() {
        let owner = TerminalOwner::Command(CommandId::new());
        let mut selector = TerminalSelector::new(None, Some("abc".into()));
        let first = selector
            .select(
                &pin(owner.clone()),
                vec![record(owner.clone(), "a", Some("abc123"))],
            )
            .unwrap();
        assert_eq!(first.len(), 1);
        assert_eq!(selector.container.as_deref(), Some("abc123"));
        // A later container sharing the prefix never steals the viewer.
        let later = selector
            .select(
                &pin(owner.clone()),
                vec![record(owner.clone(), "b", Some("abc123999"))],
            )
            .unwrap();
        assert!(later.is_empty());
    }

    #[test]
    fn an_ambiguous_prefix_is_refused_with_the_legal_containers() {
        let owner = TerminalOwner::Command(CommandId::new());
        let error = TerminalSelector::new(None, Some("ab".into()))
            .select(
                &pin(owner.clone()),
                vec![
                    record(owner.clone(), "a", Some("abc")),
                    record(owner.clone(), "b", Some("abd")),
                ],
            )
            .unwrap_err()
            .to_string();
        assert!(error.contains("abc, abd"), "{error}");
    }

    #[test]
    fn unreachable_owner_carries_the_typed_code() {
        let error = owner_unreachable("cmd_x", LOCAL_OWNER_REASON).to_string();
        assert!(error.starts_with(ATTACH_OWNER_UNREACHABLE), "{error}");
        assert!(error.contains("tui.backend=daemon"));
    }
}
