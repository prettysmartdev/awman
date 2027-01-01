//! `DaemonClient`: the one way a CLI command reaches the running daemon.
//!
//! Every local caller (`awman daemon status|stop|api`, `config set` live
//! apply, `awman squad …`) talks to the daemon over its owner-only local
//! listener (Unix socket or named pipe). There is no bearer key and no TCP:
//! the transport proves the caller is the daemon's owner.
use super::actions::Request;
use crate::command::error::CommandError;
use crate::data::config::env::EnvSnapshot;
use crate::data::fs::daemon_process::{Owner, Ownership};
use crate::data::fs::DataPaths;
use crate::engine::daemon::DaemonSupervisor;
use crate::engine::remote::local::{discover, LocalClient, LocalEndpoint};
use crate::engine::remote::HttpResponse;
use serde::de::DeserializeOwned;
use serde_json::Value;
use std::time::Duration;

/// A connection to the running daemon's local listener.
#[derive(Debug, Clone)]
pub struct DaemonClient {
    local: LocalClient,
    pid: u32,
    /// With the PID, which one daemon this is: PIDs are used again.
    started_at: awman_time::DateTime<awman_time::Utc>,
}

impl DaemonClient {
    /// The running daemon for `env`'s home, or `None` when none is running.
    pub fn discover(env: &EnvSnapshot) -> Result<Option<Self>, CommandError> {
        let paths = DataPaths::from_env(env)?.daemon();
        Ok(discover(&paths)?.map(Self::from_endpoint))
    }

    /// The running daemon, or [`CommandError::DaemonNotRunning`].
    pub fn connect(env: &EnvSnapshot) -> Result<Self, CommandError> {
        Self::discover(env)?.ok_or(CommandError::DaemonNotRunning)
    }

    pub fn from_endpoint(endpoint: LocalEndpoint) -> Self {
        Self {
            local: LocalClient::new(endpoint.address),
            pid: endpoint.pid,
            started_at: endpoint.sidecar.started_at,
        }
    }

    /// The daemon to stop, or `None` when nobody owns the root. An owner that
    /// can't be reached is an error, never a reason to signal the PID in a
    /// file, which may be another process's by now.
    pub fn to_stop(
        env: &EnvSnapshot,
        supervisor: &DaemonSupervisor,
    ) -> Result<Option<Self>, CommandError> {
        if let Some(client) = Self::discover(env)? {
            return Ok(Some(client));
        }
        match supervisor.ownership()? {
            Ownership::Free => Ok(None),
            Ownership::Held(owner) => Err(unreachable_owner(&owner, None)),
        }
    }

    /// Ask this daemon to drain and exit, and wait until it has given up its
    /// root. `false` when that took longer than `limit`.
    pub async fn stop(
        &self,
        supervisor: &DaemonSupervisor,
        limit: Option<Duration>,
    ) -> Result<bool, CommandError> {
        if let Err(error) = self.request_shutdown().await {
            return match supervisor.ownership()? {
                Ownership::Held(owner) if self.is(&owner) => {
                    Err(unreachable_owner(&owner, Some(&error)))
                }
                // It exited before it could answer.
                _ => Ok(true),
            };
        }
        let started = tokio::time::Instant::now();
        loop {
            // A moment in which the owner can't be told is not a release.
            match supervisor.try_ownership()? {
                Some(Ownership::Held(owner)) if self.is(&owner) => {}
                None => {}
                Some(_) => return Ok(true),
            }
            if limit.is_some_and(|limit| started.elapsed() >= limit) {
                return Ok(false);
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }

    async fn request_shutdown(&self) -> Result<(), CommandError> {
        // The same socket may now serve a successor, even with the same PID.
        let expected = serde_json::json!({"pid": self.pid, "started_at": self.started_at});
        let request = Request::post("/v1/shutdown", Some(expected));
        let answer = self.call(&request).await?;
        if answer["pid"].as_u64() == Some(u64::from(self.pid)) {
            return Ok(());
        }
        Err(CommandError::Other(
            "invalid daemon shutdown response".into(),
        ))
    }

    /// Whether `owner` can still be this daemon. What it does not name is no
    /// sign of a change.
    fn is(&self, owner: &Owner) -> bool {
        let same_start = match &owner.sidecar {
            Ok(Some(sidecar)) => sidecar.pid == self.pid && sidecar.started_at == self.started_at,
            _ => true,
        };
        same_start && owner.pid.is_none_or(|pid| pid == self.pid)
    }

    pub fn with_timeout(self, timeout: Duration) -> Self {
        Self {
            local: self.local.with_timeout(timeout),
            ..self
        }
    }

    /// The daemon's PID, as it published it.
    pub fn pid(&self) -> u32 {
        self.pid
    }

    /// Send `request` and return the response whatever its status.
    pub async fn send(&self, request: &Request) -> Result<HttpResponse, CommandError> {
        Ok(self
            .local
            .send(&request.method, &request.target(), request.body.as_ref())
            .await?)
    }

    /// Send `request`; a 4xx/5xx answer is [`CommandError::DaemonHttpStatus`]
    /// carrying the response body.
    pub async fn call(&self, request: &Request) -> Result<Value, CommandError> {
        let response = self.send(request).await?;
        if response.status >= 400 {
            return Err(CommandError::DaemonHttpStatus {
                status: response.status,
                body: body_text(&response.body),
            });
        }
        Ok(response.body)
    }

    /// [`Self::call`], deserialized.
    pub async fn call_as<T: DeserializeOwned>(&self, request: &Request) -> Result<T, CommandError> {
        serde_json::from_value(self.call(request).await?)
            .map_err(|e| CommandError::Other(format!("unexpected daemon response: {e}")))
    }

    /// Every item of a `{items, next_cursor}` list, following each cursor.
    pub async fn all(&self, request: &Request) -> Result<Vec<Value>, CommandError> {
        let mut request = request.clone();
        let mut items = Vec::new();
        loop {
            let page: crate::data::wire::List<Value> = self.call_as(&request).await?;
            items.extend(page.items);
            match page.next_cursor {
                Some(cursor) => {
                    request.query.retain(|(k, _)| k != "cursor");
                    request.query.push(("cursor".into(), cursor));
                }
                None => return Ok(items),
            }
        }
    }
}

fn unreachable_owner(owner: &Owner, error: Option<&CommandError>) -> CommandError {
    let pid = owner.pid.map(|pid| format!(" (PID {pid})"));
    let error = error.map(|error| format!(": {error}"));
    CommandError::Other(format!(
        "the awman daemon{} is running but does not answer on its local listener{}. If it is \
         still starting, retry in a moment; otherwise stop it through what started it, such as \
         its service manager or container",
        pid.unwrap_or_default(),
        error.unwrap_or_default()
    ))
}

/// A response body as the text a user sees: strings verbatim, JSON compact.
pub fn body_text(body: &Value) -> String {
    match body {
        Value::String(text) => text.clone(),
        Value::Null => String::new(),
        other => other.to_string(),
    }
}
