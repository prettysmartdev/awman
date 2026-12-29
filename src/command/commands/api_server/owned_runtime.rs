//! Command-owned agent containers (WI 0135).
//!
//! The queue worker runs each API command against [`CommandOwnedRuntime`],
//! which names every container that command launches
//! `awman-cmd-<command id>-<n>`. The container name is the one identity
//! channel every runtime tier honours, so after a daemon restart the
//! containers a cancelled command left behind are found by that prefix and
//! stopped, and no other command's agents are touched.

use std::collections::HashSet;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use tokio_util::sync::CancellationToken;

use crate::command::commands::launch_policy::settings_profile::EXECUTION_LABEL;
use crate::data::command_cleanups::{CommandCleanupStore, CommandRuntime};
use crate::data::ids::{CommandId, ExecutionId};
use crate::data::oci_identity::ImageIdentity;
use crate::data::session::Session;
use crate::engine::agent_runtime::launch_client::LaunchClient;
use crate::engine::agent_runtime::{
    AgentDetail, AgentHandle, AgentInstance, AgentRuntimeEngine, AgentStats, Capabilities,
    ImageImportRequest, ImportedImage, StopOutcome, StopRequest,
};
use crate::engine::container::options::{ContainerName, ResolvedContainerOptions};
use crate::engine::error::EngineError;
use crate::engine::lease::{Fenced, LeaseFence};

/// What follows [`command_container_prefix`] in the name of a container that
/// runs a workflow's setup or teardown.
pub(crate) const PHASE: &str = "phase-";

/// What the runtime clients of a command may take to end.
const CLIENT_BUDGET: Duration = Duration::from_secs(2);

/// The container of an agent execution under a settings profile.
fn execution_container(execution: &ExecutionId) -> String {
    format!("awman-profile-{}", execution.as_str())
}

/// Name prefix of every container launched for `command_id`.
pub fn command_container_prefix(command_id: &str) -> String {
    let id: String = command_id
        .chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .collect();
    format!("awman-cmd-{id}-")
}

/// What became of the containers a command launched.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct CommandStops {
    /// How many are confirmed gone.
    pub gone: usize,
    /// A runtime client was ended ([`CommandContainers::settle`]). A container
    /// that it had asked for can still appear.
    pub client_ended: bool,
    /// Why each of the others may still be running.
    pub not_confirmed: Vec<String>,
}

impl CommandStops {
    /// How many are gone, for a caller to which one that is not confirmed
    /// gone is a failed stop.
    pub fn into_result(self) -> Result<usize, EngineError> {
        if self.not_confirmed.is_empty() {
            return Ok(self.gone);
        }
        Err(EngineError::Container(format!(
            "containers may still be running: {}",
            self.not_confirmed.join("; ")
        )))
    }
}

/// The containers of one command.
#[derive(Debug, Clone)]
pub struct CommandContainers {
    command_id: String,
    executions: Vec<ExecutionId>,
    spare_phases: bool,
}

impl CommandContainers {
    pub fn of(command_id: &str) -> Self {
        Self {
            command_id: command_id.into(),
            executions: Vec::new(),
            spare_phases: false,
        }
    }

    /// Also those of its agent executions, which are named after the execution.
    pub fn with_executions(mut self, executions: Vec<ExecutionId>) -> Self {
        self.executions = executions;
        self
    }

    /// Only its agents. Its own process still runs, and may already be in the
    /// teardown that follows them.
    pub fn agents_only(mut self) -> Self {
        self.spare_phases = true;
        self
    }

    /// Stop and remove them, in whatever state: one that was created and
    /// never started could still start. An error means that they could not be
    /// listed. Runs on the blocking pool, where it finishes even if the
    /// caller stops waiting.
    pub async fn stop(
        self,
        runtime: Arc<dyn AgentRuntimeEngine>,
        request: StopRequest,
    ) -> Result<CommandStops, EngineError> {
        tokio::task::spawn_blocking(move || self.stop_blocking(runtime.as_ref(), &request))
            .await
            .map_err(|e| EngineError::Other(format!("the stop task failed: {e}")))?
    }

    /// [`Self::stop`] for a command that awman may have lost: an empty listing
    /// proves nothing while a runtime client can still create a container, or
    /// when another runtime is asked than the one that `launched_in` names.
    /// Runs on the blocking pool.
    pub async fn settle(
        self,
        runtime: Arc<dyn AgentRuntimeEngine>,
        request: StopRequest,
        launched_in: Option<CommandRuntime>,
    ) -> Result<CommandStops, EngineError> {
        tokio::task::spawn_blocking(move || {
            let runtime = runtime.as_ref();
            let clients = self.end_clients(runtime);
            // A container that is there is stopped, whatever the clients do.
            let mut stops = CommandStops::default();
            if let Some(launched_in) = &launched_in {
                if let Err(reason) = same_runtime(runtime, launched_in) {
                    stops.not_confirmed.push(reason);
                }
            }
            if stops.not_confirmed.is_empty() {
                stops = self.stop_blocking(runtime, &request)?;
            }
            match clients {
                Ok(ended) => stops.client_ended = ended,
                Err(error) => stops.not_confirmed.push(error.to_string()),
            }
            Ok(stops)
        })
        .await
        .map_err(|e| EngineError::Other(format!("the stop task failed: {e}")))?
    }

    /// Whether there was a client.
    fn end_clients(&self, runtime: &dyn AgentRuntimeEngine) -> Result<bool, EngineError> {
        // Without a CLI, this process or its own children are the clients.
        let Some(cli) = runtime.launch_cli() else {
            return Ok(false);
        };
        let prefix = command_container_prefix(&self.command_id);
        let mut clients = LaunchClient::with_name_prefix(&prefix).run_by(cli);
        if self.spare_phases {
            clients = clients.sparing_prefix(format!("{prefix}{PHASE}"));
        }
        for execution in &self.executions {
            clients = clients.and(execution_container(execution));
        }
        match clients.end_all(Instant::now() + CLIENT_BUDGET) {
            // Not possible on this platform. The containers are still listed
            // a second time after a restart.
            Err(EngineError::NotImplemented(_)) => Ok(false),
            result => result,
        }
    }

    fn list(&self, runtime: &dyn AgentRuntimeEngine) -> Result<Vec<AgentHandle>, EngineError> {
        let prefix = command_container_prefix(&self.command_id);
        let mut handles = runtime.list_all_with_name_prefix(&prefix)?;
        if self.spare_phases {
            let phases = format!("{prefix}{PHASE}");
            handles.retain(|handle| !handle.name.starts_with(&phases));
        }
        for execution in &self.executions {
            handles.extend(runtime.list_all_with_label(EXECUTION_LABEL, execution.as_str())?);
            handles.extend(runtime.list_all_with_name_prefix(&execution_container(execution))?);
        }
        let mut seen = std::collections::HashSet::new();
        handles.retain(|handle| seen.insert(handle.id.clone()));
        Ok(handles)
    }

    /// The containers are stopped at the same time, so this takes about as
    /// long as the slowest one.
    fn stop_blocking(
        &self,
        runtime: &dyn AgentRuntimeEngine,
        request: &StopRequest,
    ) -> Result<CommandStops, EngineError> {
        let command_id = self.command_id.as_str();
        let handles = self.list(runtime)?;
        let results: Vec<_> = std::thread::scope(|scope| {
            let stops: Vec<_> = handles
                .iter()
                .map(|handle| scope.spawn(move || runtime.stop(handle, request)))
                .collect();
            stops
                .into_iter()
                .map(|stop| stop.join().expect("container stop panicked"))
                .collect()
        });
        let mut stops = CommandStops::default();
        for (handle, result) in handles.iter().zip(results) {
            match result.and_then(StopOutcome::into_result) {
                Ok(()) => stops.gone += 1,
                Err(error) => {
                    tracing::warn!(
                        command_id,
                        container = %handle.name,
                        %error,
                        "Failed to stop a command's container"
                    );
                    stops
                        .not_confirmed
                        .push(format!("{}: {error}", handle.name));
                }
            }
        }
        Ok(stops)
    }
}

/// Why `runtime` can't tell what became of a container of `launched_in`.
fn same_runtime(
    runtime: &dyn AgentRuntimeEngine,
    launched_in: &CommandRuntime,
) -> Result<(), String> {
    let name = &launched_in.name;
    if runtime.runtime_name() != name {
        return Err(format!(
            "the command ran in the {name} runtime, but awman uses {} now; start awman with the runtime it had",
            runtime.runtime_name()
        ));
    }
    // Unknown since the launch: the same kind of runtime is all there is to
    // go by.
    let Some(endpoint) = &launched_in.endpoint else {
        return Ok(());
    };
    match runtime.project_runtime_endpoint() {
        Ok(now) if &now == endpoint => Ok(()),
        Ok(now) => Err(format!(
            "the command ran in {endpoint}, but awman uses {now} now; start awman with the {name} endpoint it had"
        )),
        Err(error) => Err(format!(
            "the {name} endpoint, which has to be {endpoint}, could not be identified: {error}"
        )),
    }
}

/// Delegates to `inner`, naming each launch that has no explicit name after
/// the command, and measures whether `/awman/output` was really mounted:
/// the entrypoint acknowledges a receipt only the mounted directory can hold.
pub struct CommandOwnedRuntime {
    inner: Arc<dyn AgentRuntimeEngine>,
    prefix: String,
    launches: AtomicU64,
    hub: Option<Arc<crate::engine::terminal_hub::TerminalHub>>,
    owner: Option<crate::data::terminal::TerminalOwnerInfo>,
    output_writer: Option<crate::data::fs::api_command_log::CommandStateWriter>,
    lease: Option<LeaseFence>,
    halt: CancellationToken,
    record: Option<(CommandCleanupStore, CommandId)>,
    recorded: Mutex<bool>,
    launched: AtomicBool,
    /// The containers whose stop is not confirmed.
    unconfirmed: Mutex<HashSet<String>>,
}

impl CommandOwnedRuntime {
    pub fn new(inner: Arc<dyn AgentRuntimeEngine>, command_id: &str) -> Self {
        Self {
            output_writer: None,
            lease: None,
            halt: CancellationToken::new(),
            record: None,
            recorded: Mutex::new(false),
            launched: AtomicBool::new(false),
            unconfirmed: Default::default(),
            hub: inner.terminal_hub(),
            owner: crate::data::ids::CommandId::parse(command_id)
                .ok()
                .map(|id| crate::data::terminal::TerminalOwnerInfo {
                    owner: crate::data::terminal::TerminalOwner::Command(id),
                    feature: crate::data::daemon_state::FeatureName::Worker,
                    source: None,
                    attempt: 1,
                    allow_remote_input: false,
                }),
            inner,
            prefix: command_container_prefix(command_id),
            launches: AtomicU64::new(0),
        }
    }

    pub fn with_hub(mut self, hub: Arc<crate::engine::terminal_hub::TerminalHub>) -> Self {
        self.hub = Some(hub);
        self
    }
    pub fn with_owner(mut self, owner: crate::data::terminal::TerminalOwnerInfo) -> Self {
        self.owner = Some(owner);
        self
    }

    /// The lease that the command runs under. Once it has ended, nothing more
    /// is launched.
    pub fn with_lease(mut self, lease: Option<LeaseFence>) -> Self {
        self.lease = lease;
        self
    }

    /// Once `halt` is cancelled, nothing more is launched.
    pub fn with_halt(mut self, halt: CancellationToken) -> Self {
        self.halt = halt;
        self
    }

    /// Record the runtime's endpoint for the command before its first launch,
    /// so that a later awman asks the same one what became of it.
    pub fn with_runtime_record(mut self, store: CommandCleanupStore, command: CommandId) -> Self {
        self.record = Some((store, command));
        self
    }

    /// Whether a container may be left although the command has ended
    /// without a cancel: a stop was not confirmed, or it `failed` after a
    /// launch, when nobody may have seen its container go.
    pub fn may_have_left_one(&self, failed: bool) -> bool {
        let unconfirmed = self.unconfirmed.lock().unwrap_or_else(|p| p.into_inner());
        !unconfirmed.is_empty() || (failed && self.launched.load(Ordering::SeqCst))
    }

    fn record_runtime(&self) -> Result<(), EngineError> {
        let Some((store, command)) = &self.record else {
            return Ok(());
        };
        let mut recorded = self.recorded.lock().unwrap_or_else(|p| p.into_inner());
        if *recorded {
            return Ok(());
        }
        let endpoint = match self.inner.project_runtime_endpoint() {
            Ok(endpoint) => Some(endpoint),
            // It has no identity, now or later.
            Err(EngineError::NotImplemented(_)) => {
                *recorded = true;
                return Ok(());
            }
            Err(error) => {
                tracing::warn!(command_id = %command, %error, "The runtime's endpoint is unknown");
                None
            }
        };
        let known = endpoint.is_some();
        let runtime = CommandRuntime {
            name: self.inner.runtime_name().into(),
            endpoint,
        };
        store.record_runtime(command, &runtime).map_err(|error| {
            EngineError::Other(format!(
                "the command's runtime could not be recorded: {error}"
            ))
        })?;
        // One that is unknown is asked for again at the next launch.
        *recorded = known;
        Ok(())
    }

    pub fn with_output_writer(
        mut self,
        writer: crate::data::fs::api_command_log::CommandStateWriter,
    ) -> Self {
        writer.record_outputs_mounted(false);
        self.output_writer = Some(writer);
        self
    }
}

impl AgentRuntimeEngine for CommandOwnedRuntime {
    // Forwarded so API-owned `ready` and launches verify the same in-image
    // CLI version as the CLI path instead of reporting `Unknown`.
    fn probe_agent_cli_version(
        &self,
        tag: &str,
        requirement: &crate::engine::agent::definition::CliMajorRequirement,
    ) -> crate::engine::container::agent_version::CliVersionStatus {
        self.inner.probe_agent_cli_version(tag, requirement)
    }
    // Crash-lease reconciliation behind the daemon needs the real answer.
    fn project_resources_present(
        &self,
        project_id: crate::data::project::ProjectId,
    ) -> Result<bool, EngineError> {
        self.inner.project_resources_present(project_id)
    }
    fn host_access_address(&self) -> Result<Option<std::net::IpAddr>, EngineError> {
        self.inner.host_access_address()
    }
    fn launch_cli(&self) -> Option<std::path::PathBuf> {
        self.inner.launch_cli()
    }
    fn project_runtime_endpoint(&self) -> Result<String, EngineError> {
        self.inner.project_runtime_endpoint()
    }
    fn inspect_image(
        &self,
        tag: &str,
    ) -> Result<Option<crate::engine::container::runtime::ImageMetadata>, EngineError> {
        self.inner.inspect_image(tag)
    }
    fn list_images_by_repo(
        &self,
        repo: &crate::data::image_inputs::RepoKey,
    ) -> Result<Vec<crate::engine::container::runtime::ImageMetadata>, EngineError> {
        self.inner.list_images_by_repo(repo)
    }
    fn remove_image(&self, reference: &str) -> Result<(), EngineError> {
        self.inner.remove_image(reference)
    }
    fn terminal_hub(&self) -> Option<Arc<crate::engine::terminal_hub::TerminalHub>> {
        self.hub.clone()
    }
    fn container_name_prefix(&self) -> Option<&str> {
        self.owner
            .as_ref()
            .and_then(|owner| {
                matches!(
                    owner.owner,
                    crate::data::terminal::TerminalOwner::Command(_)
                )
                .then_some(self.prefix.as_str())
            })
            .or_else(|| self.inner.container_name_prefix())
    }

    fn may_launch(&self) -> Result<(), EngineError> {
        match self.lease.as_ref().and_then(LeaseFence::fence_reason) {
            Some(reason) => return Err(EngineError::Other(Fenced(reason).to_string())),
            None if self.halt.is_cancelled() => {
                return Err(EngineError::Other(
                    Fenced(crate::engine::lease::FenceReason::Lost).to_string(),
                ))
            }
            None => self.inner.may_launch()?,
        }
        self.record_runtime()?;
        self.launched.store(true, Ordering::SeqCst);
        Ok(())
    }

    fn runtime_name(&self) -> &'static str {
        self.inner.runtime_name()
    }

    fn runtime_kind(&self) -> Option<crate::data::config::runtime::RuntimeKind> {
        self.inner.runtime_kind()
    }

    fn display_name(&self) -> &'static str {
        self.inner.display_name()
    }

    fn capabilities(&self) -> &Capabilities {
        self.inner.capabilities()
    }

    fn is_available(&self) -> bool {
        self.inner.is_available()
    }

    fn availability(&self) -> Result<(), EngineError> {
        self.inner.availability()
    }

    fn build(
        &self,
        mut options: ResolvedContainerOptions,
    ) -> Result<Box<dyn AgentInstance>, EngineError> {
        // The terminal records the agent under the name it was resolved as
        // (a custom agent keeps its own name). A launch states it with
        // `AgentIdentity`; without one the agent is unknown, never the
        // executable it wraps.
        use crate::engine::container::options::ModelFlagForm;
        fn model_text(model: Option<&ModelFlagForm>) -> Option<String> {
            model.map(|m| match m {
                ModelFlagForm::Argument(s) | ModelFlagForm::Shorthand(s) => s.clone(),
            })
        }
        let (agent, model) = options
            .agent_identity
            .clone()
            .unwrap_or_else(|| (String::new(), model_text(options.model.as_ref())));
        if options.name.is_none()
            && self.owner.as_ref().is_some_and(|o| {
                matches!(o.owner, crate::data::terminal::TerminalOwner::Command(_))
            })
        {
            let n = self.launches.fetch_add(1, Ordering::Relaxed);
            // Unique across re-runs of the same command, whose earlier
            // (stopped) containers may still hold a name.
            let unique = &uuid::Uuid::new_v4().simple().to_string()[..8];
            options.name = Some(ContainerName::new(format!("{}{n}-{unique}", self.prefix)));
        }
        if let Some(writer) = &self.output_writer {
            let expected = writer.output_dir();
            let mounted = options.overlays.iter().any(|overlay| {
                overlay.container_path
                    == std::path::Path::new(crate::data::fs::command_outputs::OUTPUT_MOUNT_PATH)
                    && expected.canonicalize().ok().is_some_and(|expected| {
                        overlay.host_path.canonicalize().ok().as_ref() == Some(&expected)
                    })
                    && overlay.permission
                        == crate::engine::container::options::OverlayPermission::ReadWrite
            });
            if mounted {
                if let Some(entrypoint) = &mut options.entrypoint {
                    let receipt = writer.output_mount_receipt()?;
                    let mut argv = vec![
                        "/bin/sh".into(),
                        "-c".into(),
                        "printf 1 > \"$1\" && rm -f -- \"$1\"; shift; exec \"$@\"".into(),
                        "awman-output-mount".into(),
                        receipt.to_string_lossy().into_owned(),
                    ];
                    argv.append(&mut entrypoint.0);
                    entrypoint.0 = argv;
                }
            }
        }
        self.may_launch()?;
        let instance = self.inner.build(options)?;
        Ok(match (&self.hub, &self.owner) {
            (Some(hub), Some(owner)) => crate::engine::agent_runtime::execution::with_terminal_launch(instance,
                crate::engine::agent_runtime::execution::TerminalLaunch { hub: hub.clone(), owner: owner.clone(), agent, model, runtime: self.inner.runtime_kind(), handle: Default::default(), drain: Arc::new(crate::engine::agent_runtime::output_tail::OutputTail::with_default_capacity()), automation: None }),
            _ => instance,
        })
    }

    fn list_running(&self, session: &Session) -> Result<Vec<AgentHandle>, EngineError> {
        self.inner.list_running(session)
    }

    fn list_running_all(&self) -> Result<Vec<AgentHandle>, EngineError> {
        self.inner.list_running_all()
    }

    fn stats(&self, handle: &AgentHandle) -> Result<AgentStats, EngineError> {
        self.inner.stats(handle)
    }

    fn stats_by_name(&self, name: &str) -> Result<AgentStats, EngineError> {
        self.inner.stats_by_name(name)
    }

    fn stop(
        &self,
        handle: &AgentHandle,
        request: &StopRequest,
    ) -> Result<StopOutcome, EngineError> {
        let unconfirmed = || self.unconfirmed.lock().unwrap_or_else(|p| p.into_inner());
        // Noted before the stop, which can outlive whoever waits for it.
        unconfirmed().insert(handle.id.clone());
        let stopped = self.inner.stop(handle, request);
        if matches!(stopped, Ok(StopOutcome::Gone)) {
            unconfirmed().remove(&handle.id);
        }
        stopped
    }

    fn attach(&self, handle: &AgentHandle) -> Result<Box<dyn AgentInstance>, EngineError> {
        self.inner.attach(handle)
    }

    fn list_running_with_name_prefix(&self, prefix: &str) -> Result<Vec<AgentHandle>, EngineError> {
        self.inner.list_running_with_name_prefix(prefix)
    }

    fn list_all_with_name_prefix(&self, prefix: &str) -> Result<Vec<AgentHandle>, EngineError> {
        self.inner.list_all_with_name_prefix(prefix)
    }

    fn list_all_with_label(&self, key: &str, value: &str) -> Result<Vec<AgentHandle>, EngineError> {
        self.inner.list_all_with_label(key, value)
    }

    fn list_stopped(&self) -> Result<Vec<AgentHandle>, EngineError> {
        self.inner.list_stopped()
    }

    fn resource_label(
        &self,
        handle: &AgentHandle,
        key: &str,
    ) -> Result<Option<String>, EngineError> {
        self.inner.resource_label(handle, key)
    }
    fn inspect(&self, handle: &AgentHandle) -> Result<AgentDetail, EngineError> {
        self.inner.inspect(handle)
    }

    fn protected_git_view(&self) -> bool {
        self.inner.protected_git_view()
    }
    fn reattach_after_owner_exit(&self) -> bool {
        self.inner.reattach_after_owner_exit()
    }

    fn remove_agent_checked(
        &self,
        handle: &AgentHandle,
        execution: &str,
    ) -> Result<(), EngineError> {
        self.inner.remove_agent_checked(handle, execution)
    }

    fn remove_agent(&self, id: &str) -> Result<(), EngineError> {
        self.inner.remove_agent(id)
    }

    fn image_exists(&self, tag: &str) -> Result<bool, EngineError> {
        self.inner.image_exists(tag)
    }

    fn image_home_dir(&self, tag: &str) -> Result<Option<String>, EngineError> {
        self.inner.image_home_dir(tag)
    }

    fn build_image(
        &self,
        request: &crate::engine::container::BuildRequest,
        on_line: &mut dyn FnMut(&str),
    ) -> Result<(), EngineError> {
        self.inner.build_image(request, on_line)
    }

    fn import_image(
        &self,
        request: &ImageImportRequest,
        sink: &mut dyn crate::data::message::UserMessageSink,
    ) -> Result<ImportedImage, EngineError> {
        self.inner.import_image(request, sink)
    }

    fn import_image_in(
        &self,
        request: &ImageImportRequest,
        env: &crate::data::config::env::EnvSnapshot,
        sink: &mut dyn crate::data::message::UserMessageSink,
        cancel: &crate::engine::oci::CancelToken,
    ) -> Result<ImportedImage, EngineError> {
        self.inner.import_image_in(request, env, sink, cancel)
    }

    fn import_image_cancellable(
        &self,
        request: &ImageImportRequest,
        sink: &mut dyn crate::data::message::UserMessageSink,
        cancel: &crate::engine::oci::CancelToken,
    ) -> Result<ImportedImage, EngineError> {
        self.inner.import_image_cancellable(request, sink, cancel)
    }

    fn image_identity(&self, tag: &str) -> Result<Option<ImageIdentity>, EngineError> {
        self.inner.image_identity(tag)
    }

    fn image_matches_source(&self, request: &ImageImportRequest) -> Result<bool, EngineError> {
        self.inner.image_matches_source(request)
    }
}

#[cfg(test)]
mod measurement_tests {
    //! What a launch reports is measured, never inferred from the runtime.
    //! `outputs_mounted`: only a guest that sees the command's own output
    //! directory at `/awman/output` can acknowledge the receipt. Resource
    //! metrics: a stopped agent or a failed probe reports them as
    //! unavailable, never as zero. Also the stop of a command's containers.
    use super::*;
    use crate::data::fs::api_command_log::CommandStateWriter;
    use crate::data::fs::ApiPaths;
    use crate::engine::agent_runtime::{AgentStats, ImageAcquisition};
    use crate::engine::container::options::{Entrypoint, OverlayPermission, OverlaySpec};
    use std::path::{Path, PathBuf};
    use std::sync::{Condvar, Mutex};
    use std::time::Duration;

    static CAPS: Capabilities = Capabilities {
        image_acquisition: ImageAcquisition::Build,
        per_launch_vm_settings: false,
    };

    /// Records each launch's entrypoint and fails before starting anything.
    #[derive(Default)]
    struct Recorder {
        entrypoints: Mutex<Vec<Vec<String>>>,
        running: Vec<AgentHandle>,
        stopped: Vec<AgentHandle>,
        /// `Some` answers every stats probe; `None` fails it.
        stats: Option<AgentStats>,
        stats_probes: Mutex<Vec<String>>,
        /// A stop finishes only once this many callers have arrived.
        meet: usize,
        arrivals: Mutex<usize>,
        arrived: Condvar,
        /// The agent whose stop fails.
        stuck: Option<&'static str>,
        stops: Mutex<Vec<String>>,
    }
    impl Recorder {
        fn arrive(&self) {
            *self.arrivals.lock().unwrap() += 1;
            self.arrived.notify_all();
        }
    }
    impl AgentRuntimeEngine for Recorder {
        fn remove_agent_checked(&self, _: &AgentHandle, _: &str) -> Result<(), EngineError> {
            Ok(())
        }
        fn import_image_in(
            &self,
            request: &ImageImportRequest,
            _: &crate::data::config::env::EnvSnapshot,
            sink: &mut dyn crate::data::message::UserMessageSink,
            cancel: &crate::engine::oci::CancelToken,
        ) -> Result<ImportedImage, EngineError> {
            self.import_image_cancellable(request, sink, cancel)
        }
        fn runtime_name(&self) -> &'static str {
            "docker"
        }
        fn display_name(&self) -> &'static str {
            "Docker"
        }
        fn capabilities(&self) -> &Capabilities {
            &CAPS
        }
        fn protected_git_view(&self) -> bool {
            true
        }
        fn is_available(&self) -> bool {
            true
        }
        fn probe_agent_cli_version(
            &self,
            _: &str,
            _: &crate::engine::agent::definition::CliMajorRequirement,
        ) -> crate::engine::container::agent_version::CliVersionStatus {
            crate::engine::container::agent_version::CliVersionStatus::Unknown {
                reason: "test".into(),
            }
        }
        fn image_exists(&self, _: &str) -> Result<bool, EngineError> {
            Ok(true)
        }
        fn inspect_image(
            &self,
            _: &str,
        ) -> Result<Option<crate::engine::container::runtime::ImageMetadata>, EngineError> {
            Ok(None)
        }
        fn image_home_dir(&self, _: &str) -> Result<Option<String>, EngineError> {
            Ok(None)
        }
        fn build_image(
            &self,
            _: &crate::engine::container::BuildRequest,
            _: &mut dyn FnMut(&str),
        ) -> Result<(), EngineError> {
            Ok(())
        }
        fn build(
            &self,
            options: ResolvedContainerOptions,
        ) -> Result<Box<dyn AgentInstance>, EngineError> {
            self.entrypoints
                .lock()
                .unwrap()
                .push(options.entrypoint.map(|e| e.0).unwrap_or_default());
            Err(EngineError::Other("pre-launch failure".into()))
        }
        fn list_running(&self, _: &Session) -> Result<Vec<AgentHandle>, EngineError> {
            Ok(vec![])
        }
        fn list_running_all(&self) -> Result<Vec<AgentHandle>, EngineError> {
            Ok(self.running.clone())
        }
        fn list_stopped(&self) -> Result<Vec<AgentHandle>, EngineError> {
            Ok(self.stopped.clone())
        }
        fn list_running_with_name_prefix(&self, _: &str) -> Result<Vec<AgentHandle>, EngineError> {
            Ok(self.running.clone())
        }
        fn list_all_with_name_prefix(&self, _: &str) -> Result<Vec<AgentHandle>, EngineError> {
            Ok([self.running.clone(), self.stopped.clone()].concat())
        }
        fn list_all_with_label(&self, _: &str, _: &str) -> Result<Vec<AgentHandle>, EngineError> {
            Err(EngineError::NotImplemented("test runtime labels"))
        }
        fn stats(&self, handle: &AgentHandle) -> Result<AgentStats, EngineError> {
            self.stats_probes.lock().unwrap().push(handle.id.clone());
            self.stats
                .clone()
                .ok_or_else(|| EngineError::Other("stats probe failed".into()))
        }
        fn stop(&self, handle: &AgentHandle, _: &StopRequest) -> Result<StopOutcome, EngineError> {
            self.arrive();
            let (_arrivals, waited) = self
                .arrived
                .wait_timeout_while(
                    self.arrivals.lock().unwrap(),
                    Duration::from_secs(10),
                    |arrivals| *arrivals < self.meet,
                )
                .unwrap();
            if waited.timed_out() {
                return Err(EngineError::Other("the stops did not overlap".into()));
            }
            if self.stuck == Some(handle.id.as_str()) {
                return Ok(StopOutcome::NotConfirmed {
                    reason: format!("{} is stuck", handle.id),
                });
            }
            self.stops.lock().unwrap().push(handle.id.clone());
            Ok(StopOutcome::Gone)
        }
        fn attach(&self, _: &AgentHandle) -> Result<Box<dyn AgentInstance>, EngineError> {
            Err(EngineError::Other("no attach".into()))
        }
    }

    struct Case {
        sandbox: awman_test_support::TestSandbox,
        writer: CommandStateWriter,
        recorder: Arc<Recorder>,
        runtime: CommandOwnedRuntime,
    }

    fn case(id: &'static str, create_output_dir: bool) -> Case {
        let sandbox =
            awman_test_support::TestSandbox::for_test(awman_test_support::TestCase::component(id));
        let writer =
            CommandStateWriter::new(ApiPaths::from_root(sandbox.root().join("api")), "s1", "c1");
        if create_output_dir {
            std::fs::create_dir_all(writer.output_dir()).unwrap();
        }
        let recorder = Arc::new(Recorder::default());
        let runtime =
            CommandOwnedRuntime::new(recorder.clone(), "c1").with_output_writer(writer.clone());
        Case {
            sandbox,
            writer,
            recorder,
            runtime,
        }
    }

    fn launch(case: &Case, overlays: Vec<OverlaySpec>) {
        let options = ResolvedContainerOptions {
            entrypoint: Some(Entrypoint(vec!["agent".into()])),
            overlays,
            ..Default::default()
        };
        assert!(case.runtime.build(options).is_err());
    }

    fn output_overlay(host: &Path, permission: OverlayPermission) -> OverlaySpec {
        OverlaySpec {
            host_path: host.to_path_buf(),
            container_path: PathBuf::from(crate::data::fs::command_outputs::OUTPUT_MOUNT_PATH),
            permission,
        }
    }

    fn entrypoint(case: &Case) -> Vec<String> {
        case.recorder.entrypoints.lock().unwrap()[0].clone()
    }

    #[test]
    fn a_mounted_output_dir_is_reported_only_once_the_guest_acknowledges_it() {
        let case = case(
            "command::commands::api_server::owned_runtime::measurement_tests::a_mounted_output_dir_is_reported_only_once_the_guest_acknowledges_it",
            true,
        );
        launch(
            &case,
            vec![output_overlay(
                &case.writer.output_dir(),
                OverlayPermission::ReadWrite,
            )],
        );
        let argv = entrypoint(&case);
        assert_eq!(argv[..3], ["/bin/sh", "-c", argv[2].as_str()]);
        assert_eq!(argv.last().map(String::as_str), Some("agent"));
        // The launch failed before the agent started: nothing acknowledged
        // the receipt, so the mount is not claimed.
        assert_eq!(
            case.writer.result_contributions().outputs_mounted,
            Some(false)
        );
        // The guest writes the receipt it sees under `/awman/output`.
        let guest = PathBuf::from(&argv[4]);
        assert!(guest.starts_with(crate::data::fs::command_outputs::OUTPUT_MOUNT_PATH));
        let host = case.writer.output_dir().join(guest.file_name().unwrap());
        std::fs::write(host, "1").unwrap();
        assert_eq!(
            case.writer.result_contributions().outputs_mounted,
            Some(true)
        );
    }

    #[test]
    fn an_absent_or_unmounted_output_dir_is_reported_unmounted_and_the_agent_is_unwrapped() {
        // The directory exists but the launch does not mount it.
        const ID: &str = "command::commands::api_server::owned_runtime::measurement_tests::an_absent_or_unmounted_output_dir_is_reported_unmounted_and_the_agent_is_unwrapped";
        let unmounted = case(ID, true);
        launch(&unmounted, vec![]);
        // The directory is absent on the host: no bind can deliver it.
        let absent = case(ID, false);
        launch(
            &absent,
            vec![output_overlay(
                &absent.writer.output_dir(),
                OverlayPermission::ReadWrite,
            )],
        );
        // Mounted read-only, or another directory at the guest path.
        let read_only = case(ID, true);
        launch(
            &read_only,
            vec![output_overlay(
                &read_only.writer.output_dir(),
                OverlayPermission::ReadOnly,
            )],
        );
        let elsewhere = case(ID, true);
        let other = elsewhere.sandbox.root().join("other");
        std::fs::create_dir_all(&other).unwrap();
        launch(
            &elsewhere,
            vec![output_overlay(&other, OverlayPermission::ReadWrite)],
        );
        for case in [&unmounted, &absent, &read_only, &elsewhere] {
            assert_eq!(entrypoint(case), ["agent"]);
            assert_eq!(
                case.writer.result_contributions().outputs_mounted,
                Some(false)
            );
        }
        let no_entrypoint = case(ID, true);
        assert!(no_entrypoint
            .runtime
            .build(ResolvedContainerOptions {
                overlays: vec![output_overlay(
                    &no_entrypoint.writer.output_dir(),
                    OverlayPermission::ReadWrite
                )],
                ..Default::default()
            })
            .is_err());
        assert!(entrypoint(&no_entrypoint).is_empty());
        assert_eq!(
            no_entrypoint.writer.finish_output_mounts().outputs_mounted,
            Some(false)
        );
        assert_eq!(
            crate::data::fs::command_outputs::summarize_output_dir(
                &no_entrypoint.writer.output_dir()
            )
            .files,
            0
        );
    }
    fn handle(id: &str) -> AgentHandle {
        AgentHandle {
            id: id.into(),
            image_tag: "awman-claude:latest".into(),
            name: format!("awman-{id}"),
            started_at: awman_time::Utc::now(),
        }
    }

    #[test]
    fn a_stopped_agent_or_a_failed_probe_reports_metrics_as_unavailable_never_zero() {
        let running = handle("running");
        let stopped = handle("stopped");
        let failing = Recorder {
            running: vec![running.clone()],
            stopped: vec![stopped.clone()],
            ..Default::default()
        };
        // A failed probe on a running agent: unavailable, not zero.
        let detail = failing.inspect(&running).unwrap();
        assert!(detail.running);
        assert_eq!((detail.cpu_percent, detail.memory_mb), (None, None));
        // A stopped agent is never probed and reports nothing.
        let detail = failing.inspect(&stopped).unwrap();
        assert!(!detail.running);
        assert_eq!((detail.cpu_percent, detail.memory_mb), (None, None));
        assert_eq!(*failing.stats_probes.lock().unwrap(), ["running"]);
        // A probe that answers is reported as measured, including a real zero.
        let measured = Recorder {
            running: vec![running.clone()],
            stats: Some(AgentStats {
                name: running.name.clone(),
                cpu_percent: 0.0,
                memory_mb: 12.5,
            }),
            ..Default::default()
        };
        let detail = measured.inspect(&running).unwrap();
        assert_eq!(
            (detail.cpu_percent, detail.memory_mb),
            (Some(0.0), Some(12.5))
        );
    }

    #[test]
    fn completed_launch_receipts_never_become_user_outputs() {
        const ID: &str = "command::commands::api_server::owned_runtime::measurement_tests::completed_launch_receipts_never_become_user_outputs";
        for acknowledged in [false, true] {
            let case = case(ID, true);
            launch(
                &case,
                vec![output_overlay(
                    &case.writer.output_dir(),
                    OverlayPermission::ReadWrite,
                )],
            );
            let argv = entrypoint(&case);
            let receipt = case
                .writer
                .output_dir()
                .join(Path::new(&argv[4]).file_name().unwrap());
            if acknowledged {
                std::fs::write(&receipt, "1").unwrap();
                std::fs::write(case.writer.output_dir().join("answer.json"), "{}").unwrap();
            }
            let result = case.writer.finish_output_mounts();
            assert_eq!(result.outputs_mounted, Some(acknowledged));
            assert!(!receipt.exists());
            assert_eq!(
                case.writer.result_contributions().outputs_mounted,
                Some(acknowledged)
            );
            assert_eq!(
                case.writer.finish_output_mounts().outputs_mounted,
                Some(acknowledged)
            );
            let summary =
                crate::data::fs::command_outputs::summarize_output_dir(&case.writer.output_dir());
            assert_eq!(summary.files, u64::from(acknowledged));
            assert!(!summary.incomplete);
            let listing = crate::data::fs::command_outputs::list_output_dir(
                &case.writer.output_dir(),
                &Default::default(),
            )
            .unwrap();
            assert_eq!(listing.files.len(), usize::from(acknowledged));
            if acknowledged {
                assert_eq!(listing.files[0].path, "answer.json");
            }
        }
    }

    #[tokio::test]
    async fn containers_stop_together_and_off_the_async_worker() {
        // Every stop waits for the other three and for the async task, which
        // can only arrive if the one async worker is free meanwhile. One that
        // does not run (created and never started, or exited) goes as well.
        let runtime = Arc::new(Recorder {
            running: ["a", "b", "c"].map(handle).to_vec(),
            stopped: vec![handle("d")],
            meet: 5,
            ..Default::default()
        });
        let (stops, ()) = tokio::join!(
            CommandContainers::of("c1").stop(runtime.clone(), StopRequest::graceful()),
            async { runtime.arrive() }
        );
        assert_eq!(stops.unwrap().into_result().unwrap(), 4);
        assert_eq!(runtime.stops.lock().unwrap().len(), 4);
    }

    #[tokio::test]
    async fn a_failed_stop_is_returned_and_the_other_containers_are_still_stopped() {
        let runtime = Arc::new(Recorder {
            running: ["a", "b", "c"].map(handle).to_vec(),
            stuck: Some("b"),
            ..Default::default()
        });
        let stops = CommandContainers::of("c1")
            .stop(runtime.clone(), StopRequest::graceful())
            .await
            .unwrap();
        assert_eq!((stops.gone, stops.not_confirmed.len()), (2, 1));
        let error = stops.into_result().unwrap_err();
        assert!(error.to_string().contains("b is stuck"), "{error}");
        let mut stopped = runtime.stops.lock().unwrap().clone();
        stopped.sort();
        assert_eq!(stopped, ["a", "c"]);
    }
}
