//! `ReadyFrontend` impl for the CLI.
//!
//! Asks Layer 2's Dockerfile question (`command::prompts::create_dockerfile`)
//! on a terminal; otherwise returns the CLI profile's answers from
//! `src/command/headless.rs`.

use crate::data::config::image_source_prompt::{ImageSourceAnswer, ImageSourcePrompt};
use crate::engine::error::EngineError;
use crate::engine::ready::{ReadyFrontend, ReadyPhase, ReadySummary};

use crate::frontend::cli::command_frontend::CliFrontend;

impl ReadyFrontend for CliFrontend {
    fn ask_create_dockerfile(
        &mut self,
        dockerfile_path: &std::path::Path,
    ) -> Result<bool, EngineError> {
        if self.non_interactive {
            return Ok(self.headless.create_dockerfile());
        }
        Ok(self.pick_from_prompt(&crate::command::prompts::create_dockerfile(dockerfile_path))?)
    }

    /// The questions are `command::prompts`' and asked in Layer 2's order
    /// (`source_questions::ask`), through the CLI's one keyed and text
    /// renderers: a typo asks again, Esc or ended input leaves the source
    /// unconfigured, and Ctrl-C stops `ready`.
    fn ask_image_source(
        &mut self,
        prompt: &ImageSourcePrompt,
    ) -> Result<ImageSourceAnswer, EngineError> {
        if self.non_interactive {
            return Ok(ImageSourceAnswer::Unavailable);
        }
        Ok(crate::command::commands::ready::source_questions::ask(
            prompt,
            &mut CliSourceQuestions(self),
        )?)
    }

    fn report_phase(&mut self, _phase: &ReadyPhase) {
        // Steps report actual work and the final summary reports readiness.
        // Phase transitions would duplicate those and announce work even when
        // a phase only checks an already-ready image (as with init).
    }

    fn report_summary(&mut self, summary: &ReadySummary) {
        // When --json is active, suppress the human-readable summary box on
        // stderr — only the JSON output on stdout matters.
        if self.is_json_mode() {
            return;
        }
        // The rows, outcome line and hint are the summary's own (F-23;
        // readiness now accounts for per-image build/import results too):
        // this renders them without recomputing any of that itself.
        // Write the summary box directly to stderr without the per-line
        // "awman:" prefix used for status updates — the box is multi-line
        // content that reads better unprefixed.
        let _ = write_summary(
            summary,
            crate::frontend::render_helpers::stderr_render_width(),
            &mut std::io::stderr(),
        );
    }
}

/// The CLI's renderers for the image-source questions.
struct CliSourceQuestions<'a>(&'a CliFrontend);

impl crate::command::commands::ready::source_questions::SourceQuestions for CliSourceQuestions<'_> {
    fn pick<D: Clone + PartialEq>(
        &mut self,
        prompt: &crate::data::prompt::Prompt<D>,
    ) -> Result<D, crate::command::error::CommandError> {
        self.0.pick_from_prompt(prompt)
    }
    fn text(
        &mut self,
        prompt: &crate::data::prompt::TextPrompt,
    ) -> Result<Option<String>, crate::command::error::CommandError> {
        self.0.ask_text_prompt(prompt)
    }
}

pub(crate) fn write_summary(
    summary: &ReadySummary,
    width: usize,
    stderr: &mut impl std::io::Write,
) -> std::io::Result<()> {
    let text = crate::frontend::render_helpers::render_ready_summary_with_width(summary, width);
    writeln!(stderr, "\n{text}{}", summary.outcome_line())?;
    stderr.flush()
}
