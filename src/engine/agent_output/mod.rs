//! Agent output translators (WI 0137 §4).
//!
//! A headless agent with a structured [`AgentOutputFormat`] prints a
//! machine-readable stream instead of plain text (claude `--output-format
//! stream-json --verbose`, codex `exec --json`). One translator per format
//! turns that stream into three things, from a single parse:
//!
//! 1. [`Translated::Activity`] — a `step_activity` event while the agent
//!    works: one bounded summary line, never the full tool payload;
//! 2. [`Translated::Line`] — the agent's final message as ordinary output
//!    lines, so text-only clients see the same output as before;
//! 3. [`Translated::FinalMessage`] — the same final message once, whole, for
//!    `CommandResult::final_message` (`exec prompt`).
//!
//! An unparseable line passes through as an output line; nothing is dropped.
//! [`AgentOutputFormat::Text`] uses [`PassthroughTranslator`], which emits
//! every line unchanged and no activity or final message.
//!
//! Layering: this is Layer 1. It knows nothing about event buses or result
//! rows; the API frontend (Layer 3) feeds it lines from the container's
//! stdout and maps each [`Translated`] onto an event or a result field.
//!
//! The per-format translators are registered in [`translator_for`].

mod claude_stream_json;
mod codex_json;
mod cursor_stream_json;
pub mod line_framer;
pub mod native_observation;
mod provider_json;

use std::sync::Arc;

pub use crate::data::agent_output_format::AgentOutputFormat;
pub use crate::data::execution_event::{StepActivityKind, STEP_ACTIVITY_SUMMARY_MAX_CHARS};

/// Which container stream a line arrived on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OutputStream {
    Stdout,
    Stderr,
}

/// One thing a translator produced from the agent's stream.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Translated {
    /// An ordinary output line, emitted as `StdoutLine` / `StderrLine`.
    Line { stream: OutputStream, text: String },
    /// A `step_activity` event. `summary` is already bounded to
    /// [`STEP_ACTIVITY_SUMMARY_MAX_CHARS`] characters and contains no newline.
    Activity {
        kind: StepActivityKind,
        summary: String,
    },
    /// The agent's final message, whole. Emitted at most once per run, after
    /// the same text has been emitted as [`Translated::Line`]s.
    FinalMessage(String),
}

/// Turns an agent's output stream into [`Translated`] items, one input line
/// at a time. Implementations are plain state machines: no I/O, no clocks.
#[derive(Debug, Clone, Default)]
pub struct NativeObservation {
    pub identity: Option<crate::data::settings_profile::NativeSessionId>,
    /// A valid terminal success record was seen (and nothing contradicted it).
    pub completed: bool,
    /// A terminal failure record was seen. Latched: no later record clears it.
    pub failed: bool,
    /// The confirmed answer carried by the terminal success record.
    pub final_message: Option<String>,
    /// A recognized terminal record was malformed, or terminal records
    /// conflicted. Latched; it defeats any success.
    pub protocol_error: Option<String>,
}

impl NativeObservation {
    /// Fold one terminal outcome record. The first outcome latches; an
    /// identical duplicate is ignored and a conflicting one (a different
    /// outcome or answer) is a protocol error, never a reset.
    pub fn terminal(&mut self, success: bool, answer: Option<String>) {
        if self.protocol_error.is_some() {
            return;
        }
        if self.completed || self.failed {
            if self.completed != success || (success && self.final_message != answer) {
                self.completed = false;
                self.protocol_error = Some("conflicting terminal records".into());
            }
            return;
        }
        if success {
            self.completed = true;
            self.final_message = answer;
        } else {
            self.failed = true;
        }
    }

    /// A recognized required record failed validation.
    pub fn protocol(&mut self, reason: &str) {
        if self.protocol_error.is_none() {
            self.protocol_error = Some(reason.to_owned());
        }
        self.completed = false;
    }
}
pub trait AgentOutputTranslator: Send {
    fn native_observation(&self) -> NativeObservation {
        NativeObservation::default()
    }

    /// Feed one line (without its trailing newline). Returns what the line
    /// produced, in emission order; an empty vector is fine.
    fn feed_line(&mut self, stream: OutputStream, line: &str) -> Vec<Translated>;

    /// The stream ended. Flush anything buffered (a final message that was
    /// never terminated, a partial frame passed through as a line).
    fn finish(&mut self) -> Vec<Translated>;
}

/// The translator for an agent that prints plain text: every line passes
/// through unchanged, and there is no activity feed and no final message.
#[derive(Debug, Default)]
pub struct PassthroughTranslator;

impl AgentOutputTranslator for PassthroughTranslator {
    fn feed_line(&mut self, stream: OutputStream, line: &str) -> Vec<Translated> {
        vec![Translated::Line {
            stream,
            text: line.to_string(),
        }]
    }

    fn finish(&mut self) -> Vec<Translated> {
        Vec::new()
    }
}

/// The translator for `format`.
///
/// `Text` is the passthrough; structured formats each have one parser.
pub fn translator_for(format: AgentOutputFormat) -> Box<dyn AgentOutputTranslator> {
    match format {
        AgentOutputFormat::OpenCodeJson
        | AgentOutputFormat::OpenCodeV2Json
        | AgentOutputFormat::CopilotJson
        | AgentOutputFormat::ClineJson
        | AgentOutputFormat::AntigravityStreamJson => {
            Box::new(provider_json::Translator::new(format))
        }
        AgentOutputFormat::Text => Box::new(PassthroughTranslator),
        AgentOutputFormat::ClaudeStreamJson => Box::new(claude_stream_json::Translator::default()),
        AgentOutputFormat::CodexJson => Box::new(codex_json::Translator::default()),
        AgentOutputFormat::CursorStreamJson => Box::new(cursor_stream_json::Translator::default()),
    }
}

/// Masking also hides bare numbers, and `{"n":***}` is no JSON: the agent's
/// final result would be lost. Read such a masked number as `null`. A masked
/// `is_error` is never guessed: that frame stays unreadable, so a failure
/// cannot pass for a success. `None` when `line` needs no repair or has none.
fn with_masked_numbers_as_null(line: &str) -> Option<String> {
    use crate::engine::auth::redaction::RedactionSet;
    let parses = |text: &str| serde_json::from_str::<serde::de::IgnoredAny>(text).is_ok();
    if !line.contains(RedactionSet::MARK) || parses(line) {
        return None;
    }
    let mut out = String::with_capacity(line.len());
    let mut rest = line;
    while let Some(first) = rest.chars().next() {
        let end = if first == '"' {
            let mut escaped = false;
            let close = rest[1..].find(|c| {
                let closes = c == '"' && !escaped;
                escaped = c == '\\' && !escaped;
                closes
            })?;
            close + 2
        } else if "{}[],:".contains(first) || first.is_whitespace() {
            first.len_utf8()
        } else {
            rest.find(|c: char| "{}[],:\"".contains(c) || c.is_whitespace())
                .unwrap_or(rest.len())
        };
        let (token, after) = rest.split_at(end);
        if first != '"' && token.contains(RedactionSet::MARK) {
            let key = out.trim_end().strip_suffix(':').map(str::trim_end);
            if key.is_some_and(|key| key.ends_with("\"is_error\"")) {
                return None;
            }
            out.push_str("null");
        } else {
            out.push_str(token);
        }
        rest = after;
    }
    parses(&out).then_some(out)
}

/// Redact complete input before the translator trims, removes controls or
/// bounds an activity summary. The shared set includes JSON escaped forms.
pub fn translator_for_redacted(
    format: AgentOutputFormat,
    redaction: crate::engine::auth::redaction::RedactionSet,
) -> Box<dyn AgentOutputTranslator> {
    struct Redacted {
        structured: bool,
        inner: Box<dyn AgentOutputTranslator>,
        redaction: crate::engine::auth::redaction::RedactionSet,
    }
    impl AgentOutputTranslator for Redacted {
        fn native_observation(&self) -> NativeObservation {
            self.inner.native_observation()
        }
        fn feed_line(&mut self, stream: OutputStream, line: &str) -> Vec<Translated> {
            let line = self.redaction.redact(line);
            let repaired = (self.structured && stream == OutputStream::Stdout)
                .then(|| with_masked_numbers_as_null(&line))
                .flatten();
            self.inner.feed_line(stream, &repaired.unwrap_or(line))
        }
        fn finish(&mut self) -> Vec<Translated> {
            self.inner.finish()
        }
    }
    Box::new(Redacted {
        structured: format.is_structured(),
        inner: translator_for(format),
        redaction,
    })
}

/// Shared emission keeps the displayed transcript and result message identical.
fn final_message(message: String) -> Vec<Translated> {
    // WI 0147: apply the same redaction as ordinary output to this message.
    let mut items: Vec<_> = message
        .lines()
        .map(|line| Translated::Line {
            stream: OutputStream::Stdout,
            text: line.to_owned(),
        })
        .collect();
    items.push(Translated::FinalMessage(message));
    items
}

fn activity(kind: StepActivityKind, summary: &str) -> Translated {
    // WI 0147: apply the same redaction as ordinary output to this summary.
    Translated::Activity {
        kind,
        summary: bound_summary(summary),
    }
}

fn passthrough(stream: OutputStream, line: &str) -> Vec<Translated> {
    vec![Translated::Line {
        stream,
        text: line.to_owned(),
    }]
}

/// Where a translated [`Translated::FinalMessage`] goes: the API frontend
/// builds one from `CommandStateWriter::record_final_message`, so the message
/// reaches `CommandResult::final_message` without the translator or the
/// frontend knowing about result rows.
pub type FinalMessageSink = Arc<dyn Fn(String) + Send + Sync>;

/// Bound a `step_activity` summary: first line only, control characters
/// dropped, at most [`STEP_ACTIVITY_SUMMARY_MAX_CHARS`] characters with a
/// trailing ellipsis when cut. Translators pass every summary through this.
pub fn bound_summary(text: &str) -> String {
    let first_line = text
        .split(['\n', '\r', '\u{85}', '\u{2028}', '\u{2029}'])
        .next()
        .unwrap_or_default();
    let cleaned: String = first_line.chars().filter(|c| !c.is_control()).collect();
    let trimmed = cleaned.trim();
    if trimmed.chars().count() <= STEP_ACTIVITY_SUMMARY_MAX_CHARS {
        return trimmed.to_string();
    }
    let mut cut: String = trimmed
        .chars()
        .take(STEP_ACTIVITY_SUMMARY_MAX_CHARS - 1)
        .collect();
    cut.push('…');
    cut
}

/// Shared container lifecycle presentation used by API commands and setup.
pub fn container_status_message(status: &crate::engine::agent_runtime::AgentStatus) -> String {
    use crate::engine::agent_runtime::AgentStatus;
    match status {
        AgentStatus::Building => "Building container image...".to_string(),
        AgentStatus::Pulling => "Pulling container image...".to_string(),
        AgentStatus::Starting => "Starting container...".to_string(),
        AgentStatus::Running { container_name } => {
            format!("Container running: {container_name}")
        }
        AgentStatus::Stopping => "Stopping container...".to_string(),
        AgentStatus::Exited(code) => format!("Container exited with code {code}"),
        AgentStatus::Failed(reason) => format!("Container failed: {reason}"),
    }
}

#[cfg(test)]
mod redaction_tests {
    use super::*;

    /// A masked number is skipped, and nothing else about a frame is guessed.
    #[test]
    fn a_masked_number_keeps_the_result_and_a_masked_error_flag_never_succeeds() {
        let observe = |secret: &str, result: &str| {
            let set = crate::engine::auth::redaction::RedactionSet::new();
            set.add(crate::data::secret::SecretString::new(secret));
            let mut t = translator_for_redacted(AgentOutputFormat::ClaudeStreamJson, set);
            t.feed_line(OutputStream::Stdout, result);
            t.native_observation()
        };
        let o = observe(
            "32",
            r#"{"type":"result","is_error":false,"n":[32, 3200,-32.5],"result":"a \" 32, b"}"#,
        );
        assert!(o.completed, "{o:?}");
        assert_eq!(o.final_message.as_deref(), Some("a \" ***, b"));
        for (secret, result) in [
            ("true", r#"{"type":"result","is_error":true,"result":"x"}"#),
            ("ru", r#"{"type":"result","is_error" : true,"result":"x"}"#),
            (
                "32",
                r#"{"type":"result","is_error":false,"n":32,"result":"x""#,
            ),
            (
                "32",
                r#"{"type":"result","is_error":false,"n":32,"result":32}"#,
            ),
        ] {
            let o = observe(secret, result);
            assert!(!o.completed, "{secret} {result}: {o:?}");
        }
        let o = observe("32", r#"{"type":"result","is_error":true,"n":32}"#);
        assert!(o.failed && !o.completed, "{o:?}");
    }

    #[test]
    fn summaries_redact_before_truncation_trimming_and_control_removal() {
        let set = crate::engine::auth::redaction::RedactionSet::new();
        let secret = "test-secret-across-the-summary-boundary";
        set.add(crate::data::secret::SecretString::new(secret));
        set.add(crate::data::secret::SecretString::new(
            "test\tcontrol-secret",
        ));
        let mut translator = translator_for_redacted(AgentOutputFormat::CodexJson, set);
        for command in [
            format!("{} {secret}", "x".repeat(175)),
            "test\tcontrol-secret".into(),
        ] {
            let wire = serde_json::json!({"type":"item.started","item":{"type":"command_execution","command":command}}).to_string();
            let events = translator.feed_line(OutputStream::Stdout, &wire);
            let summary = match &events[0] {
                Translated::Activity { summary, .. } => summary,
                _ => panic!("activity missing"),
            };
            assert!(summary.contains("***"), "{summary}");
            assert!(!summary.contains("test-secret"));
            assert!(!summary.contains("control-secret"));
            assert!(summary.chars().count() <= STEP_ACTIVITY_SUMMARY_MAX_CHARS);
        }
    }
}
