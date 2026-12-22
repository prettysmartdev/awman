//! Open sessions and settings profiles with an owner or pending cleanup,
//! with the images, worktrees and runtime objects they hold.
//!
//! Containers that merely exist are not listed: each runtime refuses to
//! remove a running container or an image in use, and stopped containers are
//! that runtime's own cleanup candidates.

use std::path::Path;

use crate::data::cleanup::root_readers::{RootCheck, RootReader, RootReading, SharedDatabase};
use crate::data::cleanup::{RootEntry, RootKind, RootSource};
use crate::data::error::DataError;
use crate::data::fs::agent_profiles::ProfileManifest;
use crate::data::fs::api_db::{SessionEnd, SqliteSessionStore};
use crate::data::fs::private_files::read_private_json;
use crate::data::fs::DataPaths;
use crate::data::settings_profile::AGENT_PROFILES_DIR;
use crate::engine::cleanup::roots::workflows::{directories, worktree_entry, worktree_root};
use crate::engine::cleanup::roots::worktrees::image_entry;
use crate::engine::cleanup::roots::RootInputs;

const SOURCE: RootSource = RootSource::Sessions;

pub struct SessionRoots {
    inputs: RootInputs,
}

impl SessionRoots {
    pub fn new(inputs: RootInputs) -> Self {
        Self { inputs }
    }
}

/// The shared database, or `None` when there has never been one.
pub(crate) fn database(
    inputs: &RootInputs,
) -> Result<Option<std::sync::Arc<SqliteSessionStore>>, DataError> {
    match SharedDatabase::open(&inputs.env) {
        SharedDatabase::Absent => Ok(None),
        SharedDatabase::Open(store) => Ok(Some(store)),
        SharedDatabase::Unreadable(reason) => Err(DataError::Other(reason)),
    }
}

impl RootReader for SessionRoots {
    fn source(&self) -> RootSource {
        SOURCE
    }

    fn read(&self, check: RootCheck<'_>) -> Result<RootReading, DataError> {
        let worktree_root = worktree_root(&self.inputs)?;
        let mut entries = Vec::new();
        if let Some(store) = database(&self.inputs)? {
            for (session, end) in store.session_ends()? {
                check()?;
                if end == SessionEnd::Ended {
                    continue;
                }
                let owner = format!("session {}", session.id);
                entries.push(RootEntry::new(
                    SOURCE,
                    RootKind::ApiSession,
                    [session.id.clone()],
                    &owner,
                ));
                let checkouts = [
                    Some(session.workdir.as_str()),
                    session.cloned_path.as_deref(),
                ];
                for path in checkouts.into_iter().flatten().map(Path::new) {
                    entries.push(image_entry(SOURCE, path, &owner));
                    entries.push(worktree_entry(SOURCE, &worktree_root, path, &owner));
                }
            }
            for digest in store.unfinished_execution_images()? {
                entries.push(RootEntry::new(
                    SOURCE,
                    RootKind::Image,
                    [digest],
                    "an unfinished agent execution",
                ));
            }
        }

        // <data>/repos/<repository>/<profiles>/<agent>/<name>/manifest.json
        let repositories = DataPaths::from_env(&self.inputs.env)?.root().join("repos");
        for repository in directories(&repositories)? {
            for agent in directories(&repository.join(AGENT_PROFILES_DIR))? {
                for profile in directories(&agent)? {
                    check()?;
                    let manifest =
                        read_private_json::<ProfileManifest>(&profile.join("manifest.json"))?;
                    let Some(owner) = manifest.and_then(|m| m.owner) else {
                        continue;
                    };
                    let holder = format!("settings profile {}", profile.display());
                    entries.push(RootEntry::new(
                        SOURCE,
                        RootKind::RuntimeObject,
                        [owner.resource_name],
                        &holder,
                    ));
                    entries.push(RootEntry::new(
                        SOURCE,
                        RootKind::ApiSession,
                        [owner.session_id],
                        &holder,
                    ));
                }
            }
        }
        Ok(RootReading {
            entries,
            unknown_kinds: Vec::new(),
        })
    }
}
