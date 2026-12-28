//! Selected runtime whose transient startup failure is retried by observation calls.
use std::collections::HashMap;

use crate::data::message::UserMessageSink;
use crate::data::oci_identity::ImageIdentity;
use crate::data::session::{AgentHandle, Session};
use crate::engine::agent_runtime::background::ExecOutput;
use crate::engine::agent_runtime::execution::{AgentDetail, AgentInstance, AgentStats};
use crate::engine::agent_runtime::{
    Capabilities, ImageImportRequest, ImportedImage, StopOutcome, StopRequest,
};
use crate::engine::container::options::ResolvedContainerOptions;
use crate::engine::container::runtime::ContainerImageInfo;
use crate::engine::error::EngineError;

use super::backend::ContainerBackend;
use std::sync::{Arc, Mutex};

pub(super) type OpenBackend =
    dyn Fn() -> Result<Arc<dyn ContainerBackend>, EngineError> + Send + Sync;

pub(super) struct DeferredBackend {
    open: Box<OpenBackend>,
    backend: Mutex<Option<Arc<dyn ContainerBackend>>>,
}

static CAPABILITIES: Capabilities = Capabilities {
    image_acquisition: crate::engine::agent_runtime::ImageAcquisition::Import,
    per_launch_vm_settings: true,
};

impl DeferredBackend {
    pub(super) fn new(open: Box<OpenBackend>) -> Self {
        Self {
            open,
            backend: Mutex::new(None),
        }
    }

    fn get(&self) -> Result<Arc<dyn ContainerBackend>, EngineError> {
        let mut cached = self.backend.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(backend) = cached.as_ref() {
            return Ok(backend.clone());
        }
        let backend = (self.open)()?;
        *cached = Some(backend.clone());
        Ok(backend)
    }
}

impl ContainerBackend for DeferredBackend {
    fn project_resources_present(
        &self,
        project_id: crate::data::project::ProjectId,
    ) -> Result<bool, EngineError> {
        self.get()?.project_resources_present(project_id)
    }
    fn project_runtime_endpoint(&self) -> Result<String, EngineError> {
        self.get()?.project_runtime_endpoint()
    }
    fn host_access_address(&self) -> Result<Option<std::net::IpAddr>, EngineError> {
        self.get()?.host_access_address()
    }
    fn inspect_image(
        &self,
        tag: &str,
    ) -> Result<Option<super::runtime::ImageMetadata>, EngineError> {
        self.get()?.inspect_image(tag)
    }
    fn list_images_by_repo(
        &self,
        repo: &crate::data::image_inputs::RepoKey,
    ) -> Result<Vec<super::runtime::ImageMetadata>, EngineError> {
        self.get()?.list_images_by_repo(repo)
    }

    fn kind(&self) -> crate::data::config::runtime::RuntimeKind {
        crate::data::config::runtime::RuntimeKind::BuiltinExperimental
    }
    fn name(&self) -> &'static str {
        "builtin"
    }
    fn display_name(&self) -> &'static str {
        "Builtin microVM (experimental)"
    }
    fn capabilities(&self) -> &'static Capabilities {
        &CAPABILITIES
    }
    // Match the builtin backend before initialization.
    fn protected_git_view(&self) -> bool {
        true
    }
    fn reattach_after_owner_exit(&self) -> bool {
        false
    }
    fn is_available(&self) -> Result<(), EngineError> {
        self.get()?.is_available()
    }
    fn take_notices(&self) -> Vec<String> {
        // Never forces an open: only a backend that already opened has any.
        let cached = self.backend.lock().unwrap_or_else(|e| e.into_inner());
        cached
            .as_ref()
            .map(|backend| backend.take_notices())
            .unwrap_or_default()
    }
    fn build(
        &self,
        options: ResolvedContainerOptions,
    ) -> Result<Box<dyn AgentInstance>, EngineError> {
        self.capabilities()
            .require_workspace_exclusions(&options.workspace_exclusions, self.name())?;
        self.get()?.build(options)
    }
    fn attach(&self, handle: &AgentHandle) -> Result<Box<dyn AgentInstance>, EngineError> {
        self.get()?.attach(handle)
    }
    fn list_running(&self, session: &Session) -> Result<Vec<AgentHandle>, EngineError> {
        self.get()?.list_running(session)
    }
    fn list_running_all(&self) -> Result<Vec<AgentHandle>, EngineError> {
        self.get()?.list_running_all()
    }
    fn list_running_with_name_prefix(&self, prefix: &str) -> Result<Vec<AgentHandle>, EngineError> {
        self.get()?.list_running_with_name_prefix(prefix)
    }
    fn list_all_with_name_prefix(&self, prefix: &str) -> Result<Vec<AgentHandle>, EngineError> {
        self.get()?.list_all_with_name_prefix(prefix)
    }
    fn list_all_with_label(&self, key: &str, value: &str) -> Result<Vec<AgentHandle>, EngineError> {
        self.get()?.list_all_with_label(key, value)
    }
    fn list_stopped(&self) -> Result<Vec<AgentHandle>, EngineError> {
        self.get()?.list_stopped()
    }
    fn stats(&self, handle: &AgentHandle) -> Result<AgentStats, EngineError> {
        self.get()?.stats(handle)
    }
    fn inspect(&self, handle: &AgentHandle) -> Result<AgentDetail, EngineError> {
        self.get()?.inspect(handle)
    }
    fn resource_label(
        &self,
        handle: &AgentHandle,
        key: &str,
    ) -> Result<Option<String>, EngineError> {
        self.get()?.resource_label(handle, key)
    }
    fn stop(
        &self,
        handle: &AgentHandle,
        request: &StopRequest,
    ) -> Result<StopOutcome, EngineError> {
        self.get()?.stop(handle, request)
    }
    fn remove_agent_checked(
        &self,
        handle: &AgentHandle,
        execution: &str,
    ) -> Result<(), EngineError> {
        self.get()?.remove_agent_checked(handle, execution)
    }
    fn start_project_background(
        &self,
        options: ResolvedContainerOptions,
        request: &crate::engine::container::background::BackgroundLaunchRequest<'_>,
    ) -> Result<String, EngineError> {
        self.capabilities()
            .require_workspace_exclusions(&options.workspace_exclusions, self.name())?;
        self.get()?.start_project_background(options, request)
    }
    fn remove_agent(&self, id: &str) -> Result<(), EngineError> {
        self.get()?.remove_agent(id)
    }
    fn run_probe(&self, request: &super::backend::ProbeRequest<'_>) -> Result<String, EngineError> {
        self.get()?.run_probe(request)
    }
    fn image_id(&self, tag: &str) -> Result<Option<String>, EngineError> {
        self.get()?.image_id(tag)
    }
    fn image_exists(&self, tag: &str) -> Result<bool, EngineError> {
        self.get()?.image_exists(tag)
    }
    fn image_home_dir(&self, tag: &str) -> Result<Option<String>, EngineError> {
        self.get()?.image_home_dir(tag)
    }
    fn image_identity(&self, tag: &str) -> Result<Option<ImageIdentity>, EngineError> {
        self.get()?.image_identity(tag)
    }
    fn image_matches_source(&self, request: &ImageImportRequest) -> Result<bool, EngineError> {
        self.get()?.image_matches_source(request)
    }
    fn build_image(
        &self,
        request: &crate::engine::container::BuildRequest,
        on_line: &mut dyn FnMut(&str),
    ) -> Result<(), EngineError> {
        self.get()?.build_image(request, on_line)
    }
    fn import_image(
        &self,
        request: &ImageImportRequest,
        sink: &mut dyn UserMessageSink,
    ) -> Result<ImportedImage, EngineError> {
        self.get()?.import_image(request, sink)
    }
    fn import_image_cancellable(
        &self,
        request: &ImageImportRequest,
        sink: &mut dyn crate::data::message::UserMessageSink,
        cancel: &crate::engine::oci::CancelToken,
    ) -> Result<ImportedImage, EngineError> {
        self.get()?.import_image_cancellable(request, sink, cancel)
    }

    fn import_image_cancellable_in(
        &self,
        request: &ImageImportRequest,
        env: &crate::data::config::env::EnvSnapshot,
        sink: &mut dyn UserMessageSink,
        cancel: &crate::engine::oci::CancelToken,
    ) -> Result<ImportedImage, EngineError> {
        self.get()?
            .import_image_cancellable_in(request, env, sink, cancel)
    }
    fn list_dangling_images(&self) -> Result<Vec<ContainerImageInfo>, EngineError> {
        self.get()?.list_dangling_images()
    }
    fn remove_image(&self, id: &str) -> Result<(), EngineError> {
        self.get()?.remove_image(id)
    }

    fn exec_in_background(
        &self,
        id: &str,
        command: &str,
        working_dir: &str,
        env: Option<&HashMap<String, String>>,
    ) -> Result<ExecOutput, EngineError> {
        self.get()?
            .exec_in_background(id, command, working_dir, env)
    }
    fn exec_in_background_streaming(
        &self,
        request: &crate::engine::container::background::BackgroundExecRequest<'_>,
        on_line: &mut dyn FnMut(&str),
    ) -> Result<ExecOutput, EngineError> {
        self.get()?.exec_in_background_streaming(request, on_line)
    }
    fn stop_and_remove(&self, id: &str) -> Result<(), EngineError> {
        self.get()?.stop_and_remove(id)
    }
}
