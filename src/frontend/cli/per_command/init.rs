//! `InitFrontend` impl for the CLI.
//!
//! The questions are Layer 2's (`command::prompts`), read through
//! `pick_from_prompt` like every other CLI question. A run that cannot ask
//! answers from the CLI profile in `src/command/headless.rs`.

use crate::data::config::work_items::WorkItemsConfig;
use crate::data::prompt::Prompt;
use crate::engine::error::EngineError;
use crate::engine::init::frontend::{DockerfileSetupChoice, DockerfileSetupDecision};
use crate::engine::init::{InitFrontend, InitPhase, InitSummary};

use crate::frontend::cli::command_frontend::CliFrontend;

use super::helpers::read_line;
impl InitFrontend for CliFrontend {
    fn ask_replace_aspec(&mut self) -> Result<bool, EngineError> {
        if self.non_interactive {
            return Ok(self.headless.replace_aspec());
        }
        Ok(self.pick_from_prompt(&crate::command::prompts::replace_aspec())?)
    }

    fn ask_run_audit(&mut self) -> Result<bool, EngineError> {
        if self.non_interactive {
            return Ok(self.headless.run_audit());
        }
        Ok(self.pick_from_prompt(&crate::command::prompts::run_audit())?)
    }

    fn ask_work_items_setup(&mut self) -> Result<Option<WorkItemsConfig>, EngineError> {
        if self.non_interactive {
            return Ok(self.headless.work_items_setup());
        }
        let Some(dir) = read_line(
            "Configure a work items directory? (path relative to repo root, empty to skip)",
        )?
        .filter(|dir| !dir.is_empty()) else {
            return Ok(None);
        };
        let template =
            read_line("Work item template path (empty for none):")?.filter(|t| !t.is_empty());
        Ok(Some(WorkItemsConfig {
            dir: Some(dir),
            template,
            ..WorkItemsConfig::default()
        }))
    }

    /// The wording, the options and the answer a dismissal means are
    /// `prompt`'s (F-19); `display_path` is a fact the engine resolved, shown
    /// beside the question.
    fn ask_dockerfile_setup(
        &mut self,
        prompt: &Prompt<DockerfileSetupChoice>,
        git_root: &std::path::Path,
        display_path: &str,
    ) -> Result<DockerfileSetupDecision, EngineError> {
        if self.non_interactive {
            return Ok(self.headless.dockerfile_setup());
        }
        eprintln!("awman: looked for a Dockerfile at {display_path}");
        let choice = self.pick_from_prompt(prompt)?;
        let path = if choice == DockerfileSetupChoice::UseExisting {
            read_line("Enter the path to your Dockerfile (relative to repo root):")?.map(|p| {
                if !p.is_empty() {
                    let resolved = git_root.join(&p);
                    if !resolved.exists() {
                        eprintln!("awman: warning: {p} does not exist yet; saving anyway.");
                    }
                }
                p
            })
        } else {
            None
        };
        Ok(choice.decide(prompt, path))
    }

    fn report_phase(&mut self, _phase: &InitPhase) {
        // InitPhase is an internal state-machine token; users see progress
        // through `report_step_status` and the final summary box.
    }

    fn report_summary(&mut self, summary: &InitSummary) {
        let rows = summary.steps();
        let box_str = crate::frontend::render_helpers::render_summary_box_with_width(
            "Init Summary",
            &rows,
            crate::frontend::render_helpers::stderr_render_width(),
        );
        let footer = "\nWhat's Next?\n  Run `awman` to launch the interactive TUI.\n\n  Available commands:\n    awman chat          — Start a freeform chat session with the agent\n    awman new spec      — Create a new work item from the aspec template\n    awman exec workflow — Run a workflow inside a container\n";
        let _ = std::io::Write::write_all(
            &mut std::io::stderr(),
            format!("\n{box_str}{footer}").as_bytes(),
        );
        let _ = std::io::Write::flush(&mut std::io::stderr());
    }
}
