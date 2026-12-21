//! Squad's attach resolver: `task_…` / task-name targets resolve to the
//! task's run in progress and are then followed by the generic attach code
//! (`commands::attach`). This is the only Squad code attachment reaches.

use async_trait::async_trait;
use std::sync::Arc;

use crate::command::commands::attach::resolve::{PinnedRun, ResolveError, RunResolver};
use crate::command::commands::squad::gateway::TaskGateway;
use crate::command::error::CommandError;
use crate::data::config::env::EnvSnapshot;
use crate::data::fs::{Run, RunStatus, Task};
use crate::data::ids::{TaskId, TerminalId};
use crate::data::terminal::{TerminalOwner, TerminalRecord};
use crate::data::workflow_state::WorkflowState;
use crate::engine::remote::terminal_client::{TerminalClientOptions, TerminalStream};

/// Resolves task targets through a [`TaskGateway`]. Without a gateway the
/// running daemon's gateway is located from the session environment on first
/// use.
pub struct TaskRunResolver {
    gateway: tokio::sync::OnceCell<Arc<dyn TaskGateway>>,
    env: EnvSnapshot,
}

impl TaskRunResolver {
    pub fn new(gateway: Option<Arc<dyn TaskGateway>>, env: EnvSnapshot) -> Self {
        let cell = tokio::sync::OnceCell::new();
        if let Some(gateway) = gateway {
            let _ = cell.set(gateway);
        }
        Self { gateway: cell, env }
    }

    /// The resolver `attach` uses for task targets.
    pub fn shared(gateway: Option<Arc<dyn TaskGateway>>, env: EnvSnapshot) -> Arc<dyn RunResolver> {
        Arc::new(Self::new(gateway, env))
    }

    async fn gateway(&self) -> Result<&Arc<dyn TaskGateway>, CommandError> {
        self.gateway
            .get_or_try_init(|| async {
                super::supervisor::DaemonResolver::from_env(&self.env)?
                    .gateway_for(crate::command::dispatch::catalogue::GatewayNeed::Running)
                    .await?
                    .ok_or(CommandError::DaemonNotRunning)
            })
            .await
    }

    async fn task(&self, selector: &str) -> Result<Task, CommandError> {
        let gateway = self.gateway().await?;
        if selector.starts_with("task_") {
            let id =
                TaskId::parse(selector).map_err(|error| CommandError::Other(error.to_string()))?;
            gateway
                .list()
                .await?
                .into_iter()
                .find(|task| task.id == id)
                .ok_or_else(|| CommandError::Other(format!("task {selector:?} was not found")))
        } else {
            gateway.get(selector).await
        }
    }

    async fn current_run(&self, task: &str) -> Result<Option<Run>, CommandError> {
        Ok(self
            .gateway()
            .await?
            .runs(task, 1)
            .await?
            .into_iter()
            .next()
            .filter(|run| run.status == RunStatus::Running))
    }
}

#[async_trait]
impl RunResolver for TaskRunResolver {
    async fn pin(&self, selector: &str) -> Result<PinnedRun, ResolveError> {
        let task = self.task(selector).await?;
        let run = self
            .current_run(&task.name)
            .await?
            .filter(|run| run.task_id == task.id)
            .ok_or_else(|| {
                ResolveError::NotLive(format!(
                    "no run currently in progress for task {selector:?}"
                ))
            })?;
        let instance_tab = self
            .gateway()
            .await?
            .run_tab(&crate::data::squad_tabs::RunPin {
                task_id: task.id,
                run_id: run.id.clone(),
            })
            .await?;
        Ok(PinnedRun {
            instance_tab,
            label: task.name,
            owner: TerminalOwner::Run(run.id.clone()),
            run_id: Some(run.id),
        })
    }

    async fn is_current(&self, pin: &PinnedRun) -> Result<bool, CommandError> {
        Ok(self
            .current_run(&pin.label)
            .await?
            .is_some_and(|run| Some(&run.id) == pin.run_id.as_ref()))
    }

    async fn run_terminals(&self, pin: &PinnedRun) -> Result<Vec<TerminalRecord>, CommandError> {
        let Some(run_id) = &pin.run_id else {
            return Ok(Vec::new());
        };
        self.gateway().await?.run_terminals(run_id).await
    }

    async fn workflow_state(&self, pin: &PinnedRun) -> Result<Option<WorkflowState>, CommandError> {
        if !self.is_current(pin).await? {
            return Ok(None);
        }
        let state = self.gateway().await?.workflow_state(&pin.label).await?;
        // Never publish a state read across a run replacement.
        if !self.is_current(pin).await? {
            return Ok(None);
        }
        Ok(state)
    }

    async fn open_terminal(
        &self,
        id: &TerminalId,
        options: &TerminalClientOptions,
        env: &EnvSnapshot,
    ) -> Result<TerminalStream, CommandError> {
        self.gateway().await?.open_terminal(id, options, env).await
    }
}
