//! `ReadyFrontend` impl for the CLI.
//!
//! Prompts on stdin for the Dockerfile creation decision when stdin is a TTY;
//! otherwise returns the CLI profile's answers from
//! `src/command/headless.rs`.

use crate::data::config::image_source_prompt::{ImageSourceAnswer, ImageSourcePrompt};
use crate::engine::error::EngineError;
use crate::engine::ready::{ReadyFrontend, ReadyPhase, ReadySummary};

use crate::frontend::cli::command_frontend::CliFrontend;

use super::helpers::yes_no;

impl ReadyFrontend for CliFrontend {
    fn ask_create_dockerfile(
        &mut self,
        dockerfile_path: &std::path::Path,
    ) -> Result<bool, EngineError> {
        if self.non_interactive {
            return Ok(self.headless.create_dockerfile());
        }
        Ok(yes_no(
            &format!(
                "No Dockerfile found at {}. Create one from the default template?",
                dockerfile_path.display()
            ),
            self.headless.create_dockerfile(),
        )
        .unwrap_or_else(|| self.headless.create_dockerfile()))
    }

    fn ask_image_source(&mut self, prompt: &ImageSourcePrompt) -> ImageSourceAnswer {
        if self.non_interactive {
            return ImageSourceAnswer::Unavailable;
        }
        super::ready_source_prompt::ask(
            prompt,
            &mut super::helpers::read_input_line,
            &mut std::io::stderr(),
        )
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

pub(crate) fn write_summary(
    summary: &ReadySummary,
    width: usize,
    stderr: &mut impl std::io::Write,
) -> std::io::Result<()> {
    let text = render_cli_summary(summary, width);
    writeln!(stderr, "\n{text}{}", summary.outcome_line())?;
    stderr.flush()
}

/// The ready summary box with its next step spelled as CLI commands.
pub(crate) fn render_cli_summary(summary: &ReadySummary, width: usize) -> String {
    let hint = summary.hint_with(|retry| format!("`awman {}`", retry.command_line()));
    crate::frontend::render_helpers::render_ready_summary_with_hint(summary, width, hint.as_deref())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::data::step_status::StepStatus;

    #[test]
    fn the_cli_summary_spells_its_next_step_as_an_awman_command() {
        let mut summary = ReadySummary::new("docker");
        summary.audit = StepStatus::Failed("agent exited".into());
        let text = render_cli_summary(&summary, 200);
        assert!(text.contains("`awman ready --refresh`"), "{text}");
    }
}
