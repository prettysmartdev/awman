//! The questions `awman ready` asks to configure a builtin image source
//! (WI 0158): which source, its fields, where to save it, the builder
//! opt-in, and whether to save the exact previewed write.
//!
//! Every value interpolated from the request (a tag, path, note or preview
//! line) is untrusted: each control character, including the ESC that starts
//! a terminal sequence and a line break that would fake a line, becomes
//! U+FFFD. The request and the answer keep their original values.
//!
//! No question here can write by being dismissed: walking away leaves the
//! source unconfigured, the builder off, and the configuration unsaved.

use crate::data::config::image_source_prompt::{
    ImageSourceChoiceRequest, ImageSourceField, ImageSourcePreview, ImageSourceScope,
    ImageSourceScopeOption, MissingSourceReason,
};
use crate::data::prompt::{Choice, Prompt, TextPrompt};

/// One line of untrusted text, safe to show.
fn clean(text: &str) -> String {
    text.chars()
        .map(|c| if c.is_control() { '\u{FFFD}' } else { c })
        .collect()
}

/// The key that leaves the source unconfigured, in stage 1's questions.
const LEAVE_KEY: char = 'l';
const LEAVE_LABEL: &str = "Leave unconfigured";

/// Stage 1: which source kind to import from, by its index in
/// `request.choices`; `None` leaves the source unconfigured, which is also
/// the dismissal. The body is the request's context: the image, why it has
/// no source, other images also without one, the request's notes, and where
/// a single-scope setting will be saved.
pub fn image_source_kind(request: &ImageSourceChoiceRequest) -> Prompt<Option<usize>> {
    let subject = &request.subject;
    let mut lines = vec![format!(
        "No image source is configured for {} (agent {}).",
        clean(&subject.tag),
        clean(&subject.agent)
    )];
    if let MissingSourceReason::DefaultPinned { kind } = &request.reason {
        lines.push(format!(
            "The default source is pinned to one image ({kind}), so it cannot serve this tag."
        ));
    }
    for other in &request.also_missing {
        lines.push(format!(
            "{} (agent {}) also has no source.",
            clean(&other.tag),
            clean(&other.agent)
        ));
    }
    lines.extend(request.notes.iter().map(|note| clean(note)));
    if let [only] = request.scopes.as_slice() {
        lines.push(format!(
            "The setting will be saved to the {} config ({}).",
            only.scope.as_str(),
            clean(&only.path.display().to_string())
        ));
    }
    lines.push("Where should awman import this image from?".into());
    let mut choices: Vec<Choice<Option<usize>>> = request
        .choices
        .iter()
        .enumerate()
        .map(|(index, choice)| {
            let key = char::from_digit(index as u32 + 1, 10).unwrap_or('?');
            Choice::new(
                key,
                format!("{} — {}", choice.kind, clean(&choice.description)),
                Some(index),
            )
        })
        .collect();
    choices.push(Choice::new(LEAVE_KEY, LEAVE_LABEL, None));
    Prompt::new(
        format!("Image source for {}", clean(&subject.tag)),
        lines.join("\n"),
        choices,
        Some(None),
    )
}

/// One text field of the chosen source. No default: an empty answer gives
/// no value, which Layer 2 refuses for a required field.
pub fn image_source_field(field: &ImageSourceField) -> TextPrompt {
    let optional = if field.required { "" } else { " (optional)" };
    TextPrompt::new(
        format!("{}{optional}", clean(&field.label)),
        clean(&field.help),
        None,
    )
}

/// Which config file the setting is saved to; `None` leaves the source
/// unconfigured, which is also the dismissal.
pub fn image_source_scope(options: &[ImageSourceScopeOption]) -> Prompt<Option<ImageSourceScope>> {
    let mut choices: Vec<Choice<Option<ImageSourceScope>>> = options
        .iter()
        .map(|option| {
            let key = match option.scope {
                ImageSourceScope::Repo => 'r',
                ImageSourceScope::Global => 'g',
            };
            Choice::new(
                key,
                format!(
                    "{} config — {}",
                    option.scope.as_str(),
                    clean(&option.path.display().to_string())
                ),
                Some(option.scope),
            )
        })
        .collect();
    choices.push(Choice::new(LEAVE_KEY, LEAVE_LABEL, None));
    Prompt::new(
        "Save the setting to",
        "Where should the setting be saved?",
        choices,
        Some(None),
    )
}

/// The separate builder opt-in. `default_on_dismiss` is `false`: the builder
/// is enabled only by its own explicit answer.
pub fn image_source_builder(offer: &str) -> Prompt<bool> {
    Prompt::new(
        "Enable the builder?",
        clean(offer),
        vec![
            Choice::new('y', "Enable the builder", true),
            Choice::new('n', "Leave it off", false),
        ],
        Some(false),
    )
}

/// Stage 2: save exactly the previewed write. The body is the destination,
/// the exact JSON and what every image resolves to afterwards.
/// `default_on_dismiss` is `false`: walking away writes nothing.
pub fn image_source_save(preview: &ImageSourcePreview) -> Prompt<bool> {
    let mut body = format!(
        "This sets {} in the {} config.\nFile: {}\n\n{}\n\nAfter saving:\n",
        clean(&preview.field),
        preview.scope.as_str(),
        clean(&preview.path.display().to_string()),
        preview
            .fragment
            .lines()
            .map(clean)
            .collect::<Vec<_>>()
            .join("\n")
    );
    for line in preview.effective_lines() {
        body.push_str("  ");
        body.push_str(&clean(&line));
        body.push('\n');
    }
    for note in &preview.notes {
        body.push('\n');
        body.push_str(&clean(note));
    }
    Prompt::new(
        "Save image source?",
        body,
        vec![
            Choice::new('s', "Save", true),
            Choice::new('n', "Don't save", false),
        ],
        Some(false),
    )
}
