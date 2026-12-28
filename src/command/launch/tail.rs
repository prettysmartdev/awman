//! Stage 5: the tail every launch ends in, whatever stage it failed at. It
//! owns the resources preparation created and settles them in one order:
//! prelaunch worktrees, native session identity, then the settings profile.
//!
//! The first error always wins. A later cleanup failure is reported as a
//! warning and never replaces the error that ended the launch (a failed
//! launch is never reported as `NativeSessionNotFound`).

use crate::command::automation::controller::FinishedExecution;
use crate::command::automation::launch::Exit;
use crate::command::commands::launch_policy::{
    profile_recovery,
    settings_profile::{self, ProfileSession},
};
use crate::command::commands::session_worktree::{report_kept_session_worktree, SessionWorktree};
use crate::command::dispatch::Engines;
use crate::command::error::CommandError;
use crate::command::project::worktree_guard::{LaunchMarker, PrelaunchWorktreeGuard};
use crate::data::automation::CleanupStatus;
use crate::data::fs::agent_profiles::{PublicationStatus, TurnStateAtExit};
use crate::data::message::{MessageLevel, UserMessage};
use crate::data::project::lease::ProjectUseLease;
use crate::data::session::AgentName;
use crate::data::settings_profile::{NativeSessionId, SettingsProfileName};
use crate::engine::agent_output::native_observation::NativeStream;

use super::{SessionLaunch, SessionLaunchFrontend, SessionLaunchOutcome};

/// How long the end of a run waits for the exit of a client whose output has
/// already ended.
const LATE_EXIT: std::time::Duration = std::time::Duration::from_millis(500);

pub(crate) struct LaunchTail {
    prelaunch: Option<PrelaunchWorktreeGuard>,
    worktree: Option<SessionWorktree>,
    /// Held until the launch ends; dropping releases them.
    _leases: Vec<ProjectUseLease>,
    profile: Option<ProfileSession>,
    pub native_stream: NativeStream,
    /// A headless profile run observes the agent's native session output.
    observe_native: bool,
    pub automation_finished: Option<FinishedExecution>,
    /// The exit of a cancelled run that had not come by the cancellation
    /// deadline. It can still come while the run's output drains.
    pub late_exit: Option<tokio::sync::oneshot::Receiver<Exit>>,
    /// Named in the retry command when profile cleanup stays unconfirmed.
    profile_name: Option<SettingsProfileName>,
    agent: AgentName,
}

impl LaunchTail {
    pub fn new(intent: &SessionLaunch, agent: &AgentName) -> Self {
        Self {
            profile_name: intent.flags.profile.name.clone(),
            agent: agent.clone(),
            prelaunch: None,
            worktree: None,
            _leases: Vec::new(),
            profile: None,
            native_stream: NativeStream::new(intent.flags.profile.agent_session.clone()),
            observe_native: false,
            automation_finished: None,
            late_exit: None,
        }
    }

    pub fn hold_prelaunch(&mut self, guard: PrelaunchWorktreeGuard) {
        self.prelaunch = Some(guard);
    }
    pub fn keep_worktree(&mut self, worktree: SessionWorktree) {
        self.worktree = Some(worktree);
    }
    pub fn worktree(&self) -> Option<&SessionWorktree> {
        self.worktree.as_ref()
    }
    pub fn hold_leases(&mut self, leases: Vec<ProjectUseLease>) {
        self._leases = leases;
    }
    pub fn enter_profile(&mut self, profile: Option<ProfileSession>) {
        self.profile = profile;
    }
    pub fn bind_aw_history(
        &mut self,
        run: &crate::engine::agent::AgentRunOptions,
    ) -> Result<(), CommandError> {
        if let (Some(profile), Some(manifest)) = (&mut self.profile, &run.aw_manifest) {
            profile.bind_aw_manifest(manifest)?;
        }
        Ok(())
    }
    pub fn profile(&self) -> Option<&ProfileSession> {
        self.profile.as_ref()
    }
    pub fn has_profile(&self) -> bool {
        self.profile.is_some()
    }
    pub fn profile_run_state(
        &self,
    ) -> Option<crate::engine::agent::profile_state::ProfileRunState> {
        self.profile.as_ref().map(ProfileSession::run_state)
    }

    /// A headless profile run observes the agent's native session output on
    /// its way to the frontend; any other run's output passes unchanged.
    pub fn observe_native_output(
        &mut self,
        io: Box<dyn crate::engine::agent_runtime::AgentFrontend>,
        run: &crate::engine::agent::AgentRunOptions,
        definition: &crate::engine::agent::registry::ResolvedAgent,
    ) -> Box<dyn crate::engine::agent_runtime::AgentFrontend> {
        if !self.has_profile() || !run.non_interactive || run.aw_manifest.is_some() {
            return io;
        }
        self.observe_native = true;
        crate::engine::agent_output::native_observation::with_native_observation(
            io,
            definition.output_format,
            self.native_stream.clone(),
        )
    }

    /// Keep the native session identity in the profile's record from when it
    /// is seen, so a crash after it cannot lose which conversation ran.
    pub fn observe_identity(&mut self, id: &NativeSessionId) -> Result<(), CommandError> {
        match self.profile.as_mut() {
            Some(profile) => profile.observe_native_session(id.clone()),
            None => Ok(()),
        }
    }

    /// Marks the prelaunch worktrees as owned by a started container.
    pub fn launch_marker(&self) -> LaunchMarker {
        self.prelaunch
            .as_ref()
            .map(PrelaunchWorktreeGuard::launch_marker)
            .unwrap_or_default()
    }

    /// Bind the profile to the built instance's redaction and resource name.
    pub fn bind_instance(
        &mut self,
        instance: &dyn crate::engine::agent_runtime::AgentInstance,
        engines: &Engines,
        session: &crate::data::session::Session,
        git_identity: &[(String, String)],
    ) -> Result<(), CommandError> {
        if let Some(profile) = self.profile.as_mut() {
            profile.bind_git_identity(git_identity)?;
            let caller = profile_recovery::caller_values(engines, session);
            profile.bind_run_redaction(instance.output_redaction(), &caller)?;
            profile.bind_resource(&instance.handle_preview().name)?;
        }
        Ok(())
    }

    /// The runtime is asked for the container next: keep that first, so that
    /// recovery looks for a container that a crash leaves behind.
    pub fn launch_attempted(&mut self) -> Result<(), CommandError> {
        match self.profile.as_mut() {
            Some(profile) => profile.launch_attempted(),
            None => Ok(()),
        }
    }

    pub async fn finish(
        mut self,
        mut outcome: Result<SessionLaunchOutcome, CommandError>,
        engines: &Engines,
        frontend: &mut dyn SessionLaunchFrontend,
    ) -> Result<SessionLaunchOutcome, CommandError> {
        // Image, overlay, auth, mount, plan and cancellation failures all end
        // here before a container owned the checkouts.
        if let Some(prelaunch) = self.prelaunch.take() {
            prelaunch.settle(outcome.is_err(), frontend);
        }
        let unconfirmed_resume =
            self.observe_native && !self.native_stream.exact_resume_confirmed();
        if unconfirmed_resume {
            secondary(&mut outcome, CommandError::NativeSessionNotFound, frontend);
        }
        if let Some(mut profile) = self.profile.take() {
            // Recorded before the rejection: a rejected run without this mark is
            // released as soon as no lookup finds its container. Once the
            // runtime client has ended, that is proof enough; a wait that
            // failed does not say that it has.
            let client_ended = match self.late_exit.take() {
                Some(exit) => matches!(tokio::time::timeout(LATE_EXIT, exit).await, Ok(Ok(Ok(_)))),
                None => false,
            };
            if !client_ended
                && self
                    .automation_finished
                    .as_ref()
                    .is_some_and(|f| f.automation.cleanup_status == CleanupStatus::Pending)
            {
                if let Err(error) = profile.stop_unconfirmed() {
                    secondary(&mut outcome, error, frontend);
                }
            }
            if unconfirmed_resume {
                if let Err(error) = profile.reject_native_identity() {
                    secondary(&mut outcome, error, frontend);
                }
            }
            let native = self.native_stream.identity();
            let automation_native = self
                .automation_finished
                .as_ref()
                .and_then(|f| f.automation.native_session_id.clone())
                .filter(|id| native.as_ref() != Some(id));
            for id in native.into_iter().chain(automation_native) {
                if let Err(error) = profile.observe_native_session(id) {
                    secondary(&mut outcome, error, frontend);
                }
            }
            let successful_exit = outcome.as_ref().is_ok_and(|result| result.exit_code == 0);
            let native = if !self.observe_native {
                NativeTurn::Unobserved
            } else if self.native_stream.complete() {
                NativeTurn::Completed
            } else {
                NativeTurn::Unconfirmed
            };
            let turn = RunEnd {
                successful_exit,
                native,
            }
            .turn_state();
            match profile.leave(engines.runtime.clone(), turn).await {
                Ok(m) if settings_profile::output_incomplete(&m) => {
                    secondary(
                        &mut outcome,
                        CommandError::ProfileOutputIncomplete,
                        frontend,
                    );
                }
                Ok(m) if m.state.admits_writer() => {
                    if let Some(why) = m
                        .last_publication
                        .as_ref()
                        // A publication has a reason only for refused sessions.
                        .filter(|p| matches!(p.status, PublicationStatus::Published))
                        .and_then(|p| p.reason.as_deref())
                    {
                        frontend.write_message(UserMessage {
                            level: MessageLevel::Warning,
                            text: format!(
                                "aw omitted sessions that cannot be resumed safely. {why}"
                            ),
                        });
                    }
                }
                result => {
                    let detail = result.err().map(|e| e.to_string()).unwrap_or_default();
                    let name = self
                        .profile_name
                        .as_ref()
                        .map_or_else(|| "NAME".to_string(), ToString::to_string);
                    frontend.write_message(UserMessage {
                        level: MessageLevel::Warning,
                        text: format!(
                            "Profile cleanup remains unconfirmed; run `awman agents profile close {name} --agent {}`. {detail}",
                            self.agent
                        ),
                    });
                    // An automation command never reports success or complete
                    // cleanup over an unconfirmed profile cleanup; the error
                    // it reports carries any earlier one.
                    if let Some(finished) = &self.automation_finished {
                        outcome = Err(crate::command::automation::launch::cleanup_unconfirmed(
                            finished,
                            outcome.err(),
                            &detail,
                        ));
                    }
                }
            }
        }
        if let Some(worktree) = &self.worktree {
            report_kept_session_worktree(worktree, frontend);
        }
        outcome
    }
}

/// A cleanup error becomes the outcome only when the launch itself succeeded.
fn secondary(
    outcome: &mut Result<SessionLaunchOutcome, CommandError>,
    error: CommandError,
    frontend: &mut dyn SessionLaunchFrontend,
) {
    if outcome.is_ok() {
        *outcome = Err(error);
    } else {
        frontend.write_message(UserMessage {
            level: MessageLevel::Warning,
            text: error.to_string(),
        });
    }
}

/// What a run's end says about its native turn.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum NativeTurn {
    /// Nothing observed a native completion stream (an interactive session
    /// the person ended, a workflow step).
    Unobserved,
    /// The observed native turn completed.
    Completed,
    /// The native stream was observed but never confirmed completion.
    Unconfirmed,
}

/// How a profile-backed run ended.
#[derive(Debug, Clone, Copy)]
pub(crate) struct RunEnd {
    pub successful_exit: bool,
    pub native: NativeTurn,
}

impl RunEnd {
    /// One rule for every caller. A failed run is interrupted. A successful
    /// run is complete when its native turn completed or nothing observed
    /// it; otherwise its state is unknown.
    pub(crate) fn turn_state(self) -> TurnStateAtExit {
        match (self.successful_exit, self.native) {
            (false, _) => TurnStateAtExit::Interrupted,
            (true, NativeTurn::Completed | NativeTurn::Unobserved) => TurnStateAtExit::Complete,
            (true, NativeTurn::Unconfirmed) => TurnStateAtExit::Unknown,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{NativeTurn, RunEnd};
    use crate::data::fs::agent_profiles::TurnStateAtExit;

    fn turn(successful_exit: bool, native: NativeTurn) -> TurnStateAtExit {
        RunEnd {
            successful_exit,
            native,
        }
        .turn_state()
    }

    #[test]
    fn interactive_success_is_complete_and_unconfirmed_headless_is_unknown() {
        assert!(matches!(
            turn(false, NativeTurn::Completed),
            TurnStateAtExit::Interrupted
        ));
        assert!(matches!(
            turn(true, NativeTurn::Unobserved),
            TurnStateAtExit::Complete
        ));
        assert!(matches!(
            turn(true, NativeTurn::Completed),
            TurnStateAtExit::Complete
        ));
        assert!(matches!(
            turn(true, NativeTurn::Unconfirmed),
            TurnStateAtExit::Unknown
        ));
    }
}
