//! The image-source questions, asked through a scripted renderer that
//! answers by key or text and records every word it is shown.

use std::collections::VecDeque;
use std::path::PathBuf;

use super::{ask, SourceQuestions};
use crate::command::error::CommandError;
use crate::data::config::image_source::ImageSourceKind;
use crate::data::config::image_source_prompt::*;
use crate::data::prompt::{Prompt, TextPrompt};

/// One scripted reaction to a question.
#[derive(Debug, Clone)]
enum Act {
    Key(char),
    Text(&'static str),
    Dismiss,
    Interrupt,
}

#[derive(Default)]
struct Script {
    acts: VecDeque<Act>,
    /// Every title, body and label shown.
    shown: Vec<String>,
    /// How many keyed questions were asked.
    keyed: usize,
}

impl Script {
    fn new(acts: impl IntoIterator<Item = Act>) -> Self {
        Self {
            acts: acts.into_iter().collect(),
            ..Default::default()
        }
    }
    fn next(&mut self) -> Act {
        self.acts.pop_front().expect("asked more than scripted")
    }
}

impl SourceQuestions for Script {
    fn pick<D: Clone + PartialEq>(&mut self, prompt: &Prompt<D>) -> Result<D, CommandError> {
        self.keyed += 1;
        self.shown.push(prompt.title.clone());
        self.shown.push(prompt.body.clone());
        self.shown
            .extend(prompt.choices.iter().map(|c| c.label.clone()));
        match self.next() {
            Act::Key(key) => Ok(prompt.answer_for_key(key).expect("a key of the question")),
            Act::Dismiss => prompt
                .default_on_dismiss
                .clone()
                .ok_or(CommandError::Aborted),
            Act::Interrupt => Err(CommandError::Aborted),
            Act::Text(_) => panic!("a keyed question was answered with text"),
        }
    }
    fn text(&mut self, prompt: &TextPrompt) -> Result<Option<String>, CommandError> {
        self.shown.push(prompt.title.clone());
        self.shown.push(prompt.body.clone());
        match self.next() {
            Act::Text(typed) => Ok(prompt.resolve(typed)),
            Act::Dismiss => Ok(None),
            Act::Interrupt => Err(CommandError::Aborted),
            Act::Key(_) => panic!("a text question was answered with a key"),
        }
    }
}

fn run(
    prompt: &ImageSourcePrompt,
    acts: impl IntoIterator<Item = Act>,
) -> (Result<ImageSourceAnswer, CommandError>, Script) {
    let mut script = Script::new(acts);
    let answer = ask(prompt, &mut script);
    assert!(script.acts.is_empty(), "unasked: {:?}", script.acts);
    (answer, script)
}

fn field(id: ImageSourceFieldId, label: &str, required: bool) -> ImageSourceField {
    ImageSourceField {
        id,
        label: label.into(),
        help: format!("help for {label}"),
        required,
    }
}

fn choice(
    kind: ImageSourceKind,
    fields: Vec<ImageSourceField>,
    builder: bool,
) -> ImageSourceChoice {
    ImageSourceChoice {
        kind,
        description: format!("describe {kind}"),
        fields,
        builder_offer: builder.then(|| "The builder can build missing images locally.".into()),
    }
}

fn request(scopes: usize) -> ImageSourceChoiceRequest {
    let all = [
        ImageSourceScopeOption {
            scope: ImageSourceScope::Repo,
            path: PathBuf::from("/repo/.awman/config.json"),
        },
        ImageSourceScopeOption {
            scope: ImageSourceScope::Global,
            path: PathBuf::from("/home/u/.awman/config.json"),
        },
    ];
    ImageSourceChoiceRequest {
        subject: ImageSubject {
            agent: "claude".into(),
            tag: "awman-claude:1".into(),
            is_default: true,
            installed: false,
        },
        also_missing: vec![],
        reason: MissingSourceReason::Unconfigured,
        choices: vec![
            choice(
                ImageSourceKind::DockerStore,
                vec![
                    field(ImageSourceFieldId::Host, "Docker host", false),
                    field(ImageSourceFieldId::Reference, "Image reference", false),
                ],
                true,
            ),
            choice(
                ImageSourceKind::Archive,
                vec![field(ImageSourceFieldId::Path, "Archive path", true)],
                false,
            ),
        ],
        scopes: all[..scopes].to_vec(),
        notes: vec!["Import requires an image that already exists.".into()],
    }
}

fn selected(
    kind: ImageSourceKind,
    fields: &[(ImageSourceFieldId, &str)],
    scope: ImageSourceScope,
    enable_builder: bool,
) -> ImageSourceAnswer {
    ImageSourceAnswer::Selected(ImageSourceSelection {
        kind,
        fields: fields.iter().map(|(k, v)| (*k, v.to_string())).collect(),
        scope,
        enable_builder,
    })
}

fn preview() -> ImageSourcePreview {
    ImageSourcePreview {
        scope: ImageSourceScope::Repo,
        path: PathBuf::from("/repo/.awman/config.json"),
        field: "runtime.builtin.imageSource".into(),
        fragment: "{\n  \"runtime\": {\n    \"builtin\": {}\n  }\n}".into(),
        effective: vec![EffectiveImageSource {
            agent: "claude".into(),
            tag: "awman-claude:1".into(),
            source: Some(EffectiveSource {
                kind: ImageSourceKind::Archive,
                json: "{}".into(),
                field: "runtime.builtin.imageSource".into(),
                scope: "repo".into(),
                from_this_write: true,
            }),
        }],
        builder: BuilderPreview::Unchanged { effective: false },
        notes: vec!["A note.".into()],
    }
}

#[test]
fn each_kind_returns_its_fields_scope_and_builder_answer() {
    let req = ImageSourcePrompt::Choose(request(2));
    let (answer, script) = run(
        &req,
        [
            Act::Key('1'),
            Act::Text(" unix:///x.sock "),
            Act::Text("img:1"),
            Act::Key('g'),
            Act::Key('y'),
        ],
    );
    assert_eq!(
        answer.unwrap(),
        selected(
            ImageSourceKind::DockerStore,
            &[
                (ImageSourceFieldId::Host, "unix:///x.sock"),
                (ImageSourceFieldId::Reference, "img:1")
            ],
            ImageSourceScope::Global,
            true
        )
    );
    let shown = script.shown.join("\n");
    for expected in [
        "awman-claude:1",
        "Import requires an image that already exists.",
        "/home/u/.awman/config.json",
        "The builder can build missing images locally.",
        "Leave unconfigured",
    ] {
        assert!(shown.contains(expected), "{expected:?} not in {shown}");
    }

    // Empty optional fields give no value; a dismissed builder stays off.
    let (answer, _) = run(
        &req,
        [
            Act::Key('1'),
            Act::Text(""),
            Act::Dismiss,
            Act::Key('r'),
            Act::Dismiss,
        ],
    );
    assert_eq!(
        answer.unwrap(),
        selected(
            ImageSourceKind::DockerStore,
            &[],
            ImageSourceScope::Repo,
            false
        )
    );

    // A blank required field is passed on for Layer 2 to refuse.
    let (answer, _) = run(&req, [Act::Key('2'), Act::Text(""), Act::Key('r')]);
    assert_eq!(
        answer.unwrap(),
        selected(ImageSourceKind::Archive, &[], ImageSourceScope::Repo, false)
    );
}

#[test]
fn a_single_scope_is_shown_not_asked_and_the_builder_only_when_offered() {
    let (answer, script) = run(
        &ImageSourcePrompt::Choose(request(1)),
        [Act::Key('2'), Act::Text("./a.tar")],
    );
    assert_eq!(
        answer.unwrap(),
        selected(
            ImageSourceKind::Archive,
            &[(ImageSourceFieldId::Path, "./a.tar")],
            ImageSourceScope::Repo,
            false
        )
    );
    assert_eq!(script.keyed, 1, "only the kind is a keyed question");
    assert!(script.shown[1].contains("/repo/.awman/config.json"));
}

/// Leaving the source unconfigured is a choice and every dismissal; neither
/// writes. Only an interrupt is an error, at any question of either stage.
#[test]
fn dismissal_leaves_unconfigured_and_an_interrupt_aborts() {
    let req = ImageSourcePrompt::Choose(request(2));
    for acts in [
        vec![Act::Key('l')],
        vec![Act::Dismiss],
        vec![Act::Key('2'), Act::Text("./a.tar"), Act::Key('l')],
        vec![Act::Key('2'), Act::Text("./a.tar"), Act::Dismiss],
    ] {
        let (answer, _) = run(&req, acts.clone());
        assert_eq!(
            answer.unwrap(),
            ImageSourceAnswer::LeaveUnconfigured,
            "{acts:?}"
        );
    }
    for acts in [
        vec![Act::Interrupt],
        vec![Act::Key('2'), Act::Interrupt],
        vec![Act::Key('2'), Act::Text("./a.tar"), Act::Interrupt],
        vec![
            Act::Key('1'),
            Act::Text(""),
            Act::Text(""),
            Act::Key('r'),
            Act::Interrupt,
        ],
    ] {
        let (answer, _) = run(&req, acts.clone());
        assert!(matches!(answer, Err(CommandError::Aborted)), "{acts:?}");
    }
    let confirm = ImageSourcePrompt::Confirm(preview());
    let (answer, _) = run(&confirm, [Act::Interrupt]);
    assert!(matches!(answer, Err(CommandError::Aborted)));
    for act in [Act::Key('n'), Act::Dismiss] {
        let (answer, _) = run(&confirm, [act.clone()]);
        assert_eq!(
            answer.unwrap(),
            ImageSourceAnswer::LeaveUnconfigured,
            "{act:?}"
        );
    }
}

#[test]
fn a_pinned_default_and_other_missing_images_are_explained() {
    let mut req = request(1);
    req.reason = MissingSourceReason::DefaultPinned {
        kind: ImageSourceKind::Archive,
    };
    req.also_missing = vec![ImageSubject {
        agent: "codex".into(),
        tag: "awman-codex:1".into(),
        is_default: false,
        installed: false,
    }];
    let (_, script) = run(&ImageSourcePrompt::Choose(req), [Act::Dismiss]);
    assert!(script.shown[1].contains("pinned to one image (archive)"));
    assert!(script.shown[1].contains("awman-codex:1"));
}

#[test]
fn the_preview_shows_the_destination_fragment_and_effective_lines() {
    let (answer, script) = run(&ImageSourcePrompt::Confirm(preview()), [Act::Key('s')]);
    assert_eq!(answer.unwrap(), ImageSourceAnswer::Confirmed);
    let body = &script.shown[1];
    for expected in [
        "/repo/.awman/config.json",
        "repo config",
        "runtime.builtin.imageSource",
        "\"builtin\": {}",
        "A note.",
    ] {
        assert!(body.contains(expected), "{expected:?} not in {body}");
    }
    for line in preview().effective_lines() {
        assert!(body.contains(&line), "missing {line:?}");
    }
}

/// Terminal controls a hostile checkout name could carry: a CSI screen
/// clear, an OSC 52 clipboard write, and a newline faking a line of output.
const HOSTILE: &str = "/r/x\u{1b}[2J\u{1b}]52;c;aGk=\u{7}\nawman: saved; continuing.";

fn assert_terminal_safe(shown: &[String]) {
    for text in shown {
        for control in ['\u{1b}', '\u{7}', '\u{9b}', '\u{9d}'] {
            assert!(
                !text.contains(control),
                "{control:?} reached a question: {text:?}"
            );
        }
        assert!(
            !text.lines().any(|l| l.starts_with("awman: saved")),
            "a value started its own line: {text:?}"
        );
    }
}

/// Request and preview values are made safe before any frontend shows them;
/// typed answers come back unchanged.
#[test]
fn no_question_carries_terminal_controls_from_the_request() {
    let mut req = request(2);
    req.subject.tag = format!("tag{HOSTILE}");
    req.notes = vec![HOSTILE.into()];
    for scope in &mut req.scopes {
        scope.path = PathBuf::from(HOSTILE);
    }
    req.choices[1].fields[0].help = HOSTILE.into();
    req.choices[0].builder_offer = Some(HOSTILE.into());
    let (answer, script) = run(
        &ImageSourcePrompt::Choose(req.clone()),
        [Act::Key('2'), Act::Text("./a.tar"), Act::Key('g')],
    );
    assert_terminal_safe(&script.shown);
    assert_eq!(
        answer.unwrap(),
        selected(
            ImageSourceKind::Archive,
            &[(ImageSourceFieldId::Path, "./a.tar")],
            ImageSourceScope::Global,
            false
        )
    );
    let (_, script) = run(
        &ImageSourcePrompt::Choose(req),
        [
            Act::Key('1'),
            Act::Text(""),
            Act::Text(""),
            Act::Key('r'),
            Act::Key('n'),
        ],
    );
    assert_terminal_safe(&script.shown);

    let mut preview = preview();
    preview.path = PathBuf::from(HOSTILE);
    preview.notes = vec![HOSTILE.into()];
    preview.field = HOSTILE.into();
    let (answer, script) = run(&ImageSourcePrompt::Confirm(preview), [Act::Key('s')]);
    assert_terminal_safe(&script.shown);
    assert_eq!(answer.unwrap(), ImageSourceAnswer::Confirmed);
}
