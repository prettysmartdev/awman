//! One [`config_scan`] for several commands of an operation.
//!
//! A scan starts a Git process of its own, and an operation such as a merge
//! runs some twenty commands. The scan stays right as long as the repository's
//! configuration is the same, so that is compared before each command.
use super::super::transport::TransportGuard;
use super::{checkout_command, config_scan, open_regular};
use crate::data::config::env::EnvSnapshot;
use crate::engine::error::EngineError;
use crate::engine::git::path_from_git_bytes;
use std::cell::RefCell;
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::process::Command;

/// Far above what a configuration needs. A larger one is scanned each time.
const MAX_CONFIG_BYTES: u64 = 1 << 20;

/// The files of the Git directory that say which settings the repository has.
#[derive(PartialEq, Eq)]
struct Settings([Option<Vec<u8>>; 3]);

impl Settings {
    fn read(git_dir: &Path) -> io::Result<Self> {
        let read = |path: PathBuf| {
            let file = match open_regular(&path) {
                Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
                file => file?,
            };
            let mut bytes = Vec::new();
            file.take(MAX_CONFIG_BYTES + 1).read_to_end(&mut bytes)?;
            match bytes.len() as u64 > MAX_CONFIG_BYTES {
                true => Err(io::Error::other("the file is too large")),
                false => Ok(Some(bytes)),
            }
        };
        // A linked worktree has the configuration of the main one.
        let common_dir = read(git_dir.join("commondir"))?;
        let common = common_dir.as_deref().map_or(git_dir.into(), |line| {
            git_dir.join(path_from_git_bytes(line.trim_ascii_end()))
        });
        let config = read(common.join("config"))?;
        let worktree = read(git_dir.join("config.worktree"))?;
        Ok(Self([common_dir, config, worktree]))
    }
}

/// The overrides for the commands in one Git directory.
pub(in crate::engine::git) struct KeptPins {
    /// As Git accepts it, without the `\\?\` prefix of Windows.
    git_dir: PathBuf,
    kept: RefCell<Option<(Settings, config_scan::Pins)>>,
}

impl KeptPins {
    pub fn new(git_dir: PathBuf) -> Self {
        Self {
            git_dir,
            kept: RefCell::new(None),
        }
    }

    /// As [`super::command_guarded`], for a command on this Git directory.
    pub fn command(
        &self,
        snapshot: &EnvSnapshot,
        cwd: &Path,
        guard: &TransportGuard,
    ) -> Result<Command, EngineError> {
        guard.check()?;
        let command = |pins: &config_scan::Pins| {
            let mut command = checkout_command(snapshot, cwd, pins)?;
            command.env("GIT_DIR", &self.git_dir);
            Ok(command)
        };
        let mut kept = self.kept.borrow_mut();
        let read = || Settings::read(&self.git_dir).ok();
        let settings = read();
        if let (Some(now), Some((then, pins))) = (&settings, &*kept) {
            if now == then {
                return command(pins);
            }
        }
        let view = [("GIT_DIR", self.git_dir.clone().into_os_string())];
        let pins = config_scan::scan(snapshot, cwd, guard, &view)?;
        let command = command(&pins);
        // Not if they changed during the scan. An included file can change on
        // its own.
        let same = settings == read() && !pins.includes_files();
        *kept = settings.filter(|_| same).map(|settings| (settings, pins));
        command
    }
}
