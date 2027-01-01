//! API session, terminal and execution lifecycle state: which sessions are
//! live or resumable.
//!
//! Terminals exist only in the daemon's memory. While a daemon runs, a
//! terminal may still be attached to a session that has ended, so every
//! session is unknown until it stops. Runtime objects are unknown only while
//! the database shows unfinished work. Workflow runs an API command started
//! are held by its invocation pin (`ContextPins`).

use crate::data::cleanup::root_readers::{RootCheck, RootReader, RootReading};
use crate::data::cleanup::{RootEntry, RootKind, RootSource};
use crate::data::error::DataError;
use crate::data::fs::api_db::SessionEnd;
use crate::data::fs::daemon_process::{DaemonProcess, Ownership};
use crate::data::fs::DataPaths;
use crate::engine::cleanup::roots::sessions::database;
use crate::engine::cleanup::roots::RootInputs;

const SOURCE: RootSource = RootSource::ApiSessions;

pub struct ApiSessionRoots {
    inputs: RootInputs,
}

impl ApiSessionRoots {
    pub fn new(inputs: RootInputs) -> Self {
        Self { inputs }
    }
}

/// Why a daemon of this data home may still have a terminal attached, or
/// `None` when no daemon can run. An owner without a usable PID and a start in
/// progress count, whatever the PID says.
pub(crate) fn terminal_holder(inputs: &RootInputs) -> Result<Option<String>, DataError> {
    let process = DaemonProcess::unified(DataPaths::from_env(&inputs.env)?.daemon());
    match process.try_ownership()? {
        Some(Ownership::Free) => {}
        Some(Ownership::Held(owner)) => return Ok(Some(terminal_reason(owner.pid))),
        None => return Ok(Some(terminal_reason(None))),
    }
    // Nobody holds the lock, but a daemon from before that lock would not.
    // Its PID file is enough to keep a payload, never to refuse a start.
    let Some(pid) = process.read_pid()? else {
        return Ok(None);
    };
    // Only an explicit "no such process" disproves terminal ownership.
    #[cfg(unix)]
    if (1..=i32::MAX as u32).contains(&pid)
        && matches!(
            nix::sys::signal::kill(nix::unistd::Pid::from_raw(pid as i32), None),
            Err(nix::errno::Errno::ESRCH)
        )
    {
        return Ok(None);
    }
    Ok(Some(terminal_reason(Some(pid))))
}

fn terminal_reason(pid: Option<u32>) -> String {
    let pid = pid.map_or("unknown".into(), |pid| pid.to_string());
    format!("the awman daemon (pid {pid}) may still have a terminal attached")
}

impl RootReader for ApiSessionRoots {
    fn source(&self) -> RootSource {
        SOURCE
    }

    fn read(&self, check: RootCheck<'_>) -> Result<RootReading, DataError> {
        let mut reading = RootReading::default();
        let mut unfinished = false;
        if let Some(store) = database(&self.inputs)? {
            for (session, end) in store.session_ends()? {
                check()?;
                if let SessionEnd::Held { reason } = end {
                    unfinished = true;
                    reading.entries.push(RootEntry::new(
                        SOURCE,
                        RootKind::ApiSession,
                        [session.id.clone()],
                        format!("session {} ({reason})", session.id),
                    ));
                }
            }
        }
        if let Some(reason) = terminal_holder(&self.inputs)? {
            if unfinished {
                reading
                    .unknown_kinds
                    .push((RootKind::RuntimeObject, reason.clone()));
            }
            reading.unknown_kinds.push((RootKind::ApiSession, reason));
        }
        Ok(reading)
    }
}
