//! Optional output recording for an instance command. One sink per launch,
//! even when several steps run at once. The bridge calls it on the same
//! filtered bytes it delivers to the terminal, including its final flush.
use crate::data::{
    fs::{RunLogDirectory, SharedRunLog},
    workflow_prerequisites::WorkflowPrerequisiteReport,
    workflow_state::PhaseKind,
};
use std::{
    path::PathBuf,
    sync::{Arc, OnceLock},
};

#[derive(Clone)]
pub(crate) struct LaunchLog {
    directory: RunLogDirectory,
    container: Arc<OnceLock<SharedRunLog>>,
    phase: Option<SharedRunLog>,
}

impl LaunchLog {
    pub fn running(&self, name: &str) {
        match self.directory.open_container_log(name) {
            Ok(file) => {
                tracing::info!(log_path=%file.path().display(), "container output");
                let _ = self.container.set(file);
            }
            Err(error) => tracing::warn!(%error, "could not open container log"),
        }
    }

    pub fn write(&self, bytes: &[u8]) {
        for file in self.container.get().into_iter().chain(&self.phase) {
            file.write_bytes(bytes);
        }
    }
}

pub(crate) struct RunLogs {
    directory: RunLogDirectory,
    phase: Option<SharedRunLog>,
    setup: usize,
    teardown: usize,
    pub launch: LaunchLog,
}

impl RunLogs {
    pub fn new(dir: PathBuf) -> Self {
        let directory = RunLogDirectory::new(dir);
        Self {
            launch: LaunchLog {
                directory: directory.clone(),
                container: Default::default(),
                phase: None,
            },
            directory,
            phase: None,
            setup: 0,
            teardown: 0,
        }
    }

    pub fn next_launch(&mut self) -> LaunchLog {
        self.launch = LaunchLog {
            directory: self.directory.clone(),
            container: Default::default(),
            phase: self.phase.clone(),
        };
        self.launch.clone()
    }

    pub fn begin(&mut self, kind: PhaseKind, description: &str) {
        let index = match kind {
            PhaseKind::Setup => &mut self.setup,
            PhaseKind::Teardown => &mut self.teardown,
        };
        *index += 1;
        self.phase = match self
            .directory
            .open_step_log(kind.label(), *index, description)
        {
            Ok(log) => {
                tracing::info!(log_path=%log.path().display(),"phase output");
                Some(log.into_shared())
            }
            Err(error) => {
                tracing::warn!(%error, "could not open phase log");
                None
            }
        };
    }

    pub fn line(&self, line: &str) {
        if let Some(log) = &self.phase {
            log.write_bytes(format!("{line}\n").as_bytes());
        }
    }

    pub fn finish(&mut self) {
        self.phase = None;
    }

    pub fn prerequisites(&self, report: &WorkflowPrerequisiteReport) {
        match self.directory.open_step_log("workflow", 0, "prerequisites") {
            Ok(mut log) => {
                log.write_line(&format!("# {}", report.summary_line()));
                for line in report.render_lines() {
                    log.write_line(&line);
                }
                tracing::info!(log_path=%log.path().display(),"workflow prerequisites");
            }
            Err(error) => tracing::warn!(%error,"could not open prerequisite log"),
        }
    }
}
