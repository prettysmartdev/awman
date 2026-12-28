//! The daemon's own look at every settings profile of its data folder.
//!
//! A history that waits for its secrets holds text that was never redacted,
//! so its wait has to end also when nobody uses the profile, its repository
//! or its session again. And a lost run that could not be recovered at once
//! may hold a profile that no command asks for. Neither needs a session or a
//! credential.

use std::sync::Arc;
use std::time::Duration;

use tokio_util::sync::CancellationToken;

use super::profile_recovery::ProfileRecovery;
use crate::command::dispatch::Engines;
use crate::data::config::env::EnvSnapshot;
use crate::data::error::DataError;
use crate::data::fs::agent_profiles::every_profile;
use crate::data::fs::DataPaths;
use crate::data::session::AgentName;
use crate::engine::agent::AgentRegistry;

/// How much longer than its limit a history can wait while a daemon runs and
/// the profile is not in use.
const EVERY: Duration = Duration::from_secs(10 * 60);

#[derive(Clone)]
pub struct ProfileUpkeep {
    recovery: ProfileRecovery,
    env: EnvSnapshot,
    paths: DataPaths,
}

impl ProfileUpkeep {
    pub fn new(engines: &Engines, env: &EnvSnapshot) -> Result<Self, DataError> {
        Self::with(ProfileRecovery::new(engines), env)
    }

    pub fn with(recovery: ProfileRecovery, env: &EnvSnapshot) -> Result<Self, DataError> {
        Ok(Self {
            recovery,
            env: env.clone(),
            paths: DataPaths::from_env(env)?,
        })
    }

    /// Run until `stop`. The waits are ended at once. The lost runs come a
    /// while later: the commands that they belong to are recovered first, by
    /// the daemon that can still prove their history.
    pub fn spawn(self, stop: CancellationToken) -> tokio::task::JoinHandle<()> {
        let upkeep = Arc::new(self);
        tokio::spawn(async move {
            let work = async {
                loop {
                    upkeep.clone().end_waits().await;
                    tokio::time::sleep(EVERY).await;
                    upkeep.release_lost_runs().await;
                }
            };
            tokio::select! { biased; _ = stop.cancelled() => {}, _ = work => {} }
        })
    }

    /// Delete every waiting history that is older than its limit.
    pub async fn end_waits(self: Arc<Self>) {
        let ended = tokio::task::spawn_blocking(move || {
            for (layout, manifest) in every_profile(&self.paths) {
                if let Err(error) = self.recovery.end_waits(&layout, &manifest.pending) {
                    tracing::warn!(profile = %layout.root().display(), %error, "an expired history could not be deleted yet");
                }
            }
        });
        if let Err(error) = ended.await {
            tracing::error!(%error, "looking for expired histories failed");
        }
    }

    /// Try again to release the profiles that a lost run still holds. Their
    /// histories wait for whoever can prove them.
    pub async fn release_lost_runs(&self) {
        let paths = self.paths.clone();
        let every = tokio::task::spawn_blocking(move || every_profile(&paths)).await;
        for (layout, manifest) in every.unwrap_or_default() {
            if manifest.state.admits_writer() || !layout.exists() {
                continue;
            }
            // A definition in a repository is out of reach here; a command
            // in that repository releases such a profile.
            let spec = AgentName::new(&manifest.provider)
                .ok()
                .and_then(|agent| AgentRegistry::resolve(&self.env, &agent, None).ok())
                .and_then(|definition| definition.profile_state.clone());
            let Some(spec) = spec else {
                continue;
            };
            let profile = layout.root().display();
            match self.recovery.recover_unattended(&layout, spec).await {
                Ok(outcome) => {
                    tracing::info!(%profile, ?outcome, "looked at a lost run's profile again")
                }
                Err(error) => {
                    tracing::warn!(%profile, %error, "a lost run's profile is not released yet")
                }
            }
        }
    }
}
