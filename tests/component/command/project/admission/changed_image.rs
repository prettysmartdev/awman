use awman::{
    data::session::{AgentHandle, Session},
    engine::{
        agent_runtime::*,
        container::{runtime::ImageMetadata, BuildRequest},
        error::EngineError,
    },
};
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc,
};
pub(super) struct ChangedImage {
    pub inner: Arc<super::super::chat_exec::Runtime>,
    pub changed: AtomicBool,
}
impl AgentRuntimeEngine for ChangedImage {
    fn protected_git_view(&self) -> bool {
        true
    }
    fn probe_agent_cli_version(
        &self,
        _: &str,
        _: &awman::engine::agent::definition::CliMajorRequirement,
    ) -> awman::engine::container::agent_version::CliVersionStatus {
        awman::engine::container::agent_version::CliVersionStatus::Unknown {
            reason: "test runtime".into(),
        }
    }
    fn remove_agent_checked(
        &self,
        handle: &awman::data::session::AgentHandle,
        execution: &str,
    ) -> Result<(), awman::engine::error::EngineError> {
        self.inner.remove_agent_checked(handle, execution)
    }
    fn import_image_in(
        &self,
        request: &awman::engine::agent_runtime::ImageImportRequest,
        env: &awman::data::config::env::EnvSnapshot,
        sink: &mut dyn awman::data::message::UserMessageSink,
        cancel: &awman::engine::oci::CancelToken,
    ) -> Result<awman::engine::agent_runtime::ImportedImage, awman::engine::error::EngineError>
    {
        self.inner.import_image_in(request, env, sink, cancel)
    }
    fn runtime_name(&self) -> &'static str {
        self.inner.runtime_name()
    }
    fn display_name(&self) -> &'static str {
        self.inner.display_name()
    }
    fn capabilities(&self) -> &Capabilities {
        self.inner.capabilities()
    }
    fn is_available(&self) -> bool {
        true
    }
    fn image_exists(&self, image: &str) -> Result<bool, EngineError> {
        self.inner.image_exists(image)
    }
    fn image_home_dir(&self, image: &str) -> Result<Option<String>, EngineError> {
        self.inner.image_home_dir(image)
    }
    fn inspect_image(&self, image: &str) -> Result<Option<ImageMetadata>, EngineError> {
        let mut metadata = self.inner.inspect_image(image)?;
        if self.changed.load(Ordering::SeqCst) {
            if let Some(m) = &mut metadata {
                m.id = format!("sha256:{}", "b".repeat(64));
            }
        }
        Ok(metadata)
    }
    fn build_image(
        &self,
        request: &BuildRequest,
        sink: &mut dyn FnMut(&str),
    ) -> Result<(), EngineError> {
        self.inner.build_image(request, sink)
    }
    fn build(
        &self,
        options: awman::engine::container::options::ResolvedContainerOptions,
    ) -> Result<Box<dyn AgentInstance>, EngineError> {
        self.inner.build(options)
    }
    fn list_running(&self, session: &Session) -> Result<Vec<AgentHandle>, EngineError> {
        self.inner.list_running(session)
    }
    fn list_running_all(&self) -> Result<Vec<AgentHandle>, EngineError> {
        self.inner.list_running_all()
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
    fn stats(&self, handle: &AgentHandle) -> Result<AgentStats, EngineError> {
        self.inner.stats(handle)
    }
    fn stop(
        &self,
        handle: &AgentHandle,
        request: &awman::engine::agent_runtime::StopRequest,
    ) -> Result<awman::engine::agent_runtime::StopOutcome, EngineError> {
        self.inner.stop(handle, request)
    }
    fn attach(&self, handle: &AgentHandle) -> Result<Box<dyn AgentInstance>, EngineError> {
        self.inner.attach(handle)
    }
}
