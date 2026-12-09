//! The image-source questions in order (WI 0158), asked through a
//! frontend's own renderers.
//!
//! The CLI and the instance frontend (TUI, web, relayed CLI) both answer an
//! [`ImageSourcePrompt`] by running [`ask`] over their keyed and text
//! renderers, so the questions, their words and what a dismissal means are
//! `command::prompts`' and the same everywhere. A frontend only renders.
//!
//! Every dismissal is a non-writing answer (`LeaveUnconfigured`, or the
//! builder left off); an interrupt is `Err(Aborted)` and `ready` stops.

use crate::command::error::CommandError;
use crate::command::prompts;
use crate::data::config::image_source_prompt::{
    ImageSourceAnswer, ImageSourceChoiceRequest, ImageSourcePreview, ImageSourcePrompt,
    ImageSourceSelection,
};
use crate::data::prompt::{Prompt, TextPrompt};

/// A frontend's renderers for the image-source questions.
pub(crate) trait SourceQuestions {
    /// A keyed question: its answer, or its dismissal answer.
    fn pick<D: Clone + PartialEq>(&mut self, prompt: &Prompt<D>) -> Result<D, CommandError>;
    /// A keyed question whose body may outgrow the screen (stage 2's
    /// preview). The same as [`pick`](Self::pick) unless the frontend has a
    /// scrolling form.
    fn review(&mut self, prompt: &Prompt<bool>) -> Result<bool, CommandError> {
        self.pick(prompt)
    }
    /// A text question: the resolved answer, `None` when left empty or
    /// dismissed.
    fn text(&mut self, prompt: &TextPrompt) -> Result<Option<String>, CommandError>;
}

/// Ask `prompt`'s stage and return the raw answer.
pub(crate) fn ask(
    prompt: &ImageSourcePrompt,
    questions: &mut impl SourceQuestions,
) -> Result<ImageSourceAnswer, CommandError> {
    match prompt {
        ImageSourcePrompt::Choose(request) => choose(request, questions),
        ImageSourcePrompt::Confirm(preview) => confirm(preview, questions),
    }
}

fn choose(
    request: &ImageSourceChoiceRequest,
    questions: &mut impl SourceQuestions,
) -> Result<ImageSourceAnswer, CommandError> {
    let Some(choice) = questions
        .pick(&prompts::image_source_kind(request))?
        .and_then(|index| request.choices.get(index))
    else {
        return Ok(ImageSourceAnswer::LeaveUnconfigured);
    };

    let mut fields = std::collections::BTreeMap::new();
    for field in &choice.fields {
        // An empty or dismissed field gives no value; Layer 2 refuses a
        // missing required one before anything is previewed.
        if let Some(value) = questions.text(&prompts::image_source_field(field))? {
            fields.insert(field.id, value);
        }
    }

    let scope = match request.scopes.as_slice() {
        [only] => only.scope,
        scopes => match questions.pick(&prompts::image_source_scope(scopes))? {
            Some(scope) => scope,
            None => return Ok(ImageSourceAnswer::LeaveUnconfigured),
        },
    };

    let enable_builder = match &choice.builder_offer {
        Some(offer) => questions.pick(&prompts::image_source_builder(offer))?,
        None => false,
    };

    Ok(ImageSourceAnswer::Selected(ImageSourceSelection {
        kind: choice.kind,
        fields,
        scope,
        enable_builder,
    }))
}

fn confirm(
    preview: &ImageSourcePreview,
    questions: &mut impl SourceQuestions,
) -> Result<ImageSourceAnswer, CommandError> {
    Ok(if questions.review(&prompts::image_source_save(preview))? {
        ImageSourceAnswer::Confirmed
    } else {
        ImageSourceAnswer::LeaveUnconfigured
    })
}

#[cfg(test)]
mod tests;
