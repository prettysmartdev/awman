//! On-demand preparation of one agent image on an importing runtime: the
//! path a launch and a workflow or squad step take through
//! [`crate::engine::agent::AgentEngine::ensure_agent_image`].
use super::*;
use crate::data::ready_image::{ReadyImageImportFailure, ReadyImagePlan};
use crate::engine::error::ImageStage;

/// The typed error of `result`'s failed or refused stage, if any: a failed
/// build, a failed import (an image with no configured source fails with
/// the configuration-naming text alone), or an import refused as
/// configured.
pub(crate) fn stage_error(result: &ReadyImageResult) -> Option<EngineError> {
    let stage = |stage, reason: &str| EngineError::ImageStageFailed {
        agent: Some(result.agent.clone()),
        tag: result.tag.clone(),
        stage,
        reason: reason.to_string(),
    };
    match (&result.build, &result.import) {
        (StepStatus::Failed(reason), _) => Some(stage(ImageStage::Build, reason)),
        (_, StepStatus::Failed(guidance)) if result.source_kind.is_none() => {
            Some(EngineError::ImageSourceMissing {
                agent: result.agent.clone(),
                tag: result.tag.clone(),
                guidance: guidance.clone(),
            })
        }
        (_, StepStatus::Failed(reason)) => Some(stage(ImageStage::Import, reason)),
        (_, StepStatus::Warn(reason)) => Some(stage(ImageStage::Refused, reason)),
        _ => None,
    }
}

impl AgentImagePreparer {
    /// Prepare `agent`'s image `tag` for a run. An enabled local builder
    /// that would build it checks (and builds) its source inputs; otherwise
    /// `fallback` applies (`CheckOnly` for a launch, `ImportOnly` for a
    /// workflow or squad step). When Apple Containers has lost the image's
    /// content and the builder builds it, the image is rebuilt once without
    /// cache and imported again. Every failed or refused stage is a typed
    /// error.
    pub(crate) async fn prepare_for_run(
        &mut self,
        tag: &str,
        agent: &str,
        fallback: BuildPolicy,
        sink: &mut (impl ImagePreparationSink + ?Sized),
    ) -> Result<(), EngineError> {
        use crate::data::message::{MessageLevel, UserMessage};
        let policy = self.missing_image_policy(tag, agent, fallback).await?;
        let result = self
            .prepare(&AgentImageRequest { tag, agent, policy }, sink)
            .await?;
        if !matches!(result.build, StepStatus::Failed(_))
            && result.import_failure == Some(ReadyImageImportFailure::AppleContentMissing)
            && self.missing_image_plan(tag, agent) == ReadyImagePlan::BuildAndImport
        {
            sink.write_message(UserMessage {
                level: MessageLevel::Warning,
                text: format!(
                    "Apple Containers is missing content for agent '{agent}'; rebuilding its \
                     image before starting"
                ),
            });
            let repaired = self
                .prepare(
                    &AgentImageRequest {
                        tag,
                        agent,
                        policy: BuildPolicy::Ready {
                            build: true,
                            no_cache: true,
                            refresh: false,
                        },
                    },
                    sink,
                )
                .await?;
            return stage_error(&repaired).map_or(Ok(()), Err);
        }
        stage_error(&result).map_or(Ok(()), Err)
    }
}
