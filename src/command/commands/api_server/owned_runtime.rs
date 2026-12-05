//! Command-owned agent containers (WI 0135).
//!
//! The queue worker runs each API command against [`CommandOwnedRuntime`],
//! which names every container that command launches
//! `awman-cmd-<command id>-<n>`. The container name is the one identity
//! channel every runtime tier honours, so after a daemon restart the
//! containers a cancelled command left behind are found by that prefix and
//! stopped, and no other command's agents are touched.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use crate::data::oci_identity::ImageIdentity;
use crate::data::session::Session;
use crate::engine::agent_runtime::{
    AgentDetail, AgentHandle, AgentInstance, AgentRuntimeEngine, AgentStats, Capabilities,
    ImageImportRequest, ImportedImage, ReadyAgentOptions, ResolvedAgentOptions,
};
use crate::engine::container::options::ContainerName;
use crate::engine::error::EngineError;

/// Name prefix of every container launched for `command_id`.
pub fn command_container_prefix(command_id: &str) -> String {
    let id: String = command_id
        .chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .collect();
    format!("awman-cmd-{id}-")
}

/// Stop and remove every running container launched for `command_id`, the
/// way `agents kill` does. Returns how many were stopped.
pub fn stop_command_containers(
    runtime: &dyn AgentRuntimeEngine,
    command_id: &str,
) -> Result<usize, EngineError> {
    let handles = runtime.list_running_with_name_prefix(&command_container_prefix(command_id))?;
    let mut stopped = 0;
    let mut failure = None;
    for handle in &handles {
        match crate::command::commands::agents::kill::stop_and_remove_agent(runtime, handle) {
            Ok(_) => stopped += 1,
            Err(error) => {
                tracing::warn!(
                command_id,
                container = %handle.name,
                %error,
                "Failed to stop a cancelled command's container"
                );
                failure = Some(error);
            }
        }
    }
    failure.map_or(Ok(stopped), Err)
}

/// Delegates to `inner`, naming each container-paradigm launch that has no
/// explicit name after the command. Sandbox names are deterministic per
/// worktree and are left alone.
pub struct CommandOwnedRuntime {
    inner: Arc<dyn AgentRuntimeEngine>,
    prefix: String,
    launches: AtomicU64,
    hub: Option<Arc<crate::engine::terminal_hub::TerminalHub>>,
    owner: Option<crate::data::terminal::TerminalOwnerInfo>,
    output_writer: Option<crate::data::fs::api_command_log::CommandStateWriter>,
}

impl CommandOwnedRuntime {
    pub fn new(inner: Arc<dyn AgentRuntimeEngine>, command_id: &str) -> Self {
        Self {
            output_writer: None,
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

    fn build(&self, options: ResolvedAgentOptions) -> Result<Box<dyn AgentInstance>, EngineError> {
        // The terminal records the agent under the name it was resolved as
        // (a custom agent keeps its own name). A container launch states it
        // with `AgentIdentity`; without one the agent is unknown, never the
        // executable it wraps. A sandbox launch's kit selector is that name.
        use crate::engine::container::options::ModelFlagForm;
        fn model_text(model: Option<&ModelFlagForm>) -> Option<String> {
            model.map(|m| match m {
                ModelFlagForm::Argument(s) | ModelFlagForm::Shorthand(s) => s.clone(),
            })
        }
        let (agent, model) = match &options {
            ResolvedAgentOptions::Container(opts) => opts
                .agent_identity
                .clone()
                .unwrap_or_else(|| (String::new(), model_text(opts.model.as_ref()))),
            ResolvedAgentOptions::Sandbox(opts) => {
                (opts.agent_id.clone(), model_text(opts.model.as_ref()))
            }
        };
        let options = match options {
            ResolvedAgentOptions::Container(mut container)
                if container.name.is_none()
                    && self.owner.as_ref().is_some_and(|o| {
                        matches!(o.owner, crate::data::terminal::TerminalOwner::Command(_))
                    }) =>
            {
                let n = self.launches.fetch_add(1, Ordering::Relaxed);
                // Unique across re-runs of the same command, whose earlier
                // (stopped) containers may still hold a name.
                let unique = &uuid::Uuid::new_v4().simple().to_string()[..8];
                container.name = Some(ContainerName::new(format!("{}{n}-{unique}", self.prefix)));
                ResolvedAgentOptions::Container(container)
            }
            other => other,
        };
        let mut options = options;
        if let (Some(writer), ResolvedAgentOptions::Container(options)) =
            (&self.output_writer, &mut options)
        {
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

    fn stop(&self, handle: &AgentHandle) -> Result<(), EngineError> {
        self.inner.stop(handle)
    }

    fn attach(&self, handle: &AgentHandle) -> Result<Box<dyn AgentInstance>, EngineError> {
        self.inner.attach(handle)
    }

    fn list_running_with_name_prefix(&self, prefix: &str) -> Result<Vec<AgentHandle>, EngineError> {
        self.inner.list_running_with_name_prefix(prefix)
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

    fn ready_agent(
        &self,
        agent: &str,
        opts: ReadyAgentOptions,
        sink: &mut dyn crate::data::message::UserMessageSink,
    ) -> Result<(), EngineError> {
        self.inner.ready_agent(agent, opts, sink)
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
mod forwarding_tests {
    /// Trait defaults describe a runtime that lacks an operation. A wrapper
    /// that inherits one silently changes behavior (an identity-checked
    /// removal refused, an import losing its session env), so every runtime
    /// operation is forwarded explicitly.
    #[test]
    fn command_owned_runtime_forwards_every_runtime_operation() {
        fn methods(source: &str, block_start: &str) -> std::collections::BTreeSet<String> {
            let block = &source[source.find(block_start).expect(block_start)..];
            let block = &block[..block.find("\n}\n").expect("block end")];
            block
                .lines()
                .filter_map(|line| line.strip_prefix("    fn "))
                .map(|rest| rest.split(['(', '<']).next().unwrap().to_owned())
                .collect()
        }
        let declared = methods(
            include_str!("../../../engine/agent_runtime/mod.rs"),
            "pub trait AgentRuntimeEngine",
        );
        let forwarded = methods(
            include_str!("owned_runtime.rs"),
            "impl AgentRuntimeEngine for CommandOwnedRuntime",
        );
        let missing: Vec<_> = declared.difference(&forwarded).collect();
        assert!(missing.is_empty(), "not forwarded: {missing:?}");
    }
}
