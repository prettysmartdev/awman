//! Read-only squad health projection over the unified daemon.
use crate::data::config::env::EnvSnapshot;
use crate::data::fs::daemon_process::Ownership;
use crate::data::fs::task_store::{RunStatus, Task, TaskStatus};
use crate::engine::daemon::DaemonSupervisor;
use crate::engine::error::EngineError;
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SquadHealth {
    Unknown,
    NotRunning,
    Unreachable,
    Failed,
    EnvUnmet,
    Running,
    Healthy,
}
pub struct SquadSupervisor {
    process: DaemonSupervisor,
}
impl SquadSupervisor {
    pub fn from_env(env: &EnvSnapshot) -> Result<Self, EngineError> {
        Ok(Self {
            process: DaemonSupervisor::for_paths(
                crate::data::fs::DataPaths::from_env(env)?.daemon(),
            ),
        })
    }
    pub fn health(&self, tasks: Option<&[Task]>) -> SquadHealth {
        match self.process.ownership() {
            Ok(Ownership::Free) => SquadHealth::NotRunning,
            Ok(Ownership::Held(_)) => Self::health_of_running(tasks),
            Err(_) => SquadHealth::Unreachable,
        }
    }
    pub fn health_of_running(tasks: Option<&[Task]>) -> SquadHealth {
        let Some(tasks) = tasks else {
            return SquadHealth::Unreachable;
        };
        if tasks
            .iter()
            .any(|t| t.status == TaskStatus::Active && t.last_run_status == Some(RunStatus::Failed))
        {
            SquadHealth::Failed
        } else if tasks.iter().any(|t| !t.unmet_env.is_empty()) {
            SquadHealth::EnvUnmet
        } else if tasks
            .iter()
            .any(|t| t.last_run_status == Some(RunStatus::Running))
        {
            SquadHealth::Running
        } else {
            SquadHealth::Healthy
        }
    }
}
