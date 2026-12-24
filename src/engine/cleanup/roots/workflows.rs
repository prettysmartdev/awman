//! Workflow runs that are running, paused or resumable (including failed
//! runs that can resume), with the images, worktrees and run ids they need.
//!
//! State is read from every place a run can keep it that awman can name: the
//! known repositories, every directory under the worktree root, the private
//! state roots of named-project runs, the per-command copies of API sessions,
//! and the location each run recorded for itself. A run directory with no
//! recorded location (a run of an earlier awman, or a dynamic run that never
//! reached its first step) may belong to a repository awman cannot name, so
//! it is reported as referenced.
//!
//! State in a squad run directory is not listed: a scheduled run always
//! starts fresh and is never resumed. While it runs, its scratch lease
//! protects it.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use crate::data::checkout_paths::teardown::TeardownStore;
use crate::data::checkout_paths::WorktreePaths;
use crate::data::cleanup::root_readers::{RootCheck, RootReader, RootReading};
use crate::data::cleanup::{NodeIdentity, RootEntry, RootKind, RootSource};
use crate::data::error::DataError;
use crate::data::fs::context_dirs::ContextDirResolver;
use crate::data::fs::data_paths::data_home;
use crate::data::fs::path_guard::TrustedBase;
use crate::data::fs::ApiPaths;
use crate::data::workflow_state::WorkflowState;
use crate::data::workflow_state_store::WorkflowStateStore;
use crate::engine::cleanup::roots::worktrees::{image_entry, known_repositories};
use crate::engine::cleanup::roots::RootInputs;

const SOURCE: RootSource = RootSource::Workflows;

pub struct WorkflowRoots {
    inputs: RootInputs,
}

impl WorkflowRoots {
    pub fn new(inputs: RootInputs) -> Self {
        Self { inputs }
    }
}

/// `~/.awman/worktrees` in its trusted spelling.
pub(crate) fn worktree_root(inputs: &RootInputs) -> Result<TrustedBase, DataError> {
    Ok(TrustedBase::resolve(
        &WorktreePaths::from_env(&inputs.env)?.root(),
    ))
}

/// The real directories directly inside `dir`. Absent is empty.
pub(crate) fn directories(dir: &Path) -> Result<Vec<PathBuf>, DataError> {
    let entries = match std::fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(DataError::io(dir, e)),
    };
    let mut found = Vec::new();
    for entry in entries {
        let entry = entry.map_err(|e| DataError::io(dir, e))?;
        if entry
            .file_type()
            .map_err(|e| DataError::io(entry.path(), e))?
            .is_dir()
        {
            found.push(entry.path());
        }
    }
    found.sort();
    Ok(found)
}

/// Whether the user already discarded the worktree at `path`: only the
/// directory of an incomplete teardown is left, so nothing in it can resume.
fn is_discarded(teardowns: &TeardownStore, path: &Path) -> Result<bool, DataError> {
    let node = std::fs::symlink_metadata(path)
        .ok()
        .and_then(|meta| NodeIdentity::from_metadata(&meta));
    Ok(teardowns
        .load(path)?
        .is_some_and(|r| r.node.is_some() && r.node == node))
}

/// The checkouts that can hold workflow state: every known repository and
/// everything in the worktree root that the user has not discarded.
pub(crate) fn state_checkouts(inputs: &RootInputs) -> Result<BTreeSet<PathBuf>, DataError> {
    let teardowns = TeardownStore::from_env(&inputs.env)?;
    let mut checkouts = known_repositories(inputs)?;
    for repository in directories(&worktree_root(inputs)?)? {
        for checkout in directories(&repository)? {
            if !is_discarded(&teardowns, &checkout)? {
                checkouts.insert(checkout);
            }
        }
    }
    Ok(checkouts)
}

struct Collector {
    entries: Vec<RootEntry>,
    worktree_root: PathBuf,
}

impl Collector {
    /// `at` is where the run's state is kept; `root` its checkout, if known.
    fn unfinished(
        &mut self,
        at: &Path,
        root: Option<&Path>,
        state: &WorkflowState,
    ) -> Result<(), DataError> {
        let owner = format!(
            "unfinished workflow {} ({})",
            state.workflow_name,
            at.display()
        );
        self.entries.push(RootEntry::new(
            SOURCE,
            RootKind::WorkflowRun,
            [state.invocation_id.to_string()],
            &owner,
        ));
        self.entries.push(RootEntry::new(
            SOURCE,
            RootKind::RuntimeObject,
            state.step_containers.values().cloned(),
            &owner,
        ));
        if let Some(root) = root {
            self.checkout(root, &owner);
        }
        if let Some(run) = &state.project_run {
            self.entries.push(RootEntry::new(
                SOURCE,
                RootKind::Image,
                run.images.values().cloned(),
                &owner,
            ));
            // The saved plan names every checkout of the run. Its strings
            // are matched instead of decoding it, because decoding refuses a
            // plan whose sources changed, and that must not drop references.
            let mut paths = BTreeSet::new();
            let plan = serde_json::from_str::<serde_json::Value>(&run.plan)
                .map_err(|e| DataError::config_parse(at, e))?;
            absolute_paths(&plan, &mut paths);
            for path in paths {
                self.checkout(&path, &owner);
            }
        }
        Ok(())
    }

    fn checkout(&mut self, root: &Path, owner: &str) {
        self.entries.push(image_entry(SOURCE, root, owner));
        self.entries
            .push(worktree_entry(SOURCE, &self.worktree_root, root, owner));
    }
}

/// A reference to the worktree at or around `path`.
pub(crate) fn worktree_entry(
    source: RootSource,
    worktree_root: &Path,
    path: &Path,
    owner: &str,
) -> RootEntry {
    let resolved = path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
    let mut keys = vec![
        path.to_string_lossy().into_owned(),
        resolved.to_string_lossy().into_owned(),
    ];
    // Something inside a checkout keeps the checkout.
    if let Ok(relative) = resolved.strip_prefix(worktree_root) {
        let leaf: PathBuf = relative.components().take(2).collect();
        keys.push(worktree_root.join(leaf).to_string_lossy().into_owned());
    }
    RootEntry::new(source, RootKind::Worktree, keys, owner)
}

fn absolute_paths(value: &serde_json::Value, out: &mut BTreeSet<PathBuf>) {
    match value {
        serde_json::Value::String(text) => {
            // The plan nests its project pin as a JSON string.
            if let Ok(nested @ serde_json::Value::Object(_)) = serde_json::from_str(text) {
                absolute_paths(&nested, out);
            } else if Path::new(text).is_absolute() {
                out.insert(PathBuf::from(text));
            }
        }
        serde_json::Value::Array(items) => items.iter().for_each(|v| absolute_paths(v, out)),
        serde_json::Value::Object(map) => map.values().for_each(|v| absolute_paths(v, out)),
        _ => {}
    }
}

impl RootReader for WorkflowRoots {
    fn source(&self) -> RootSource {
        SOURCE
    }

    fn read(&self, check: RootCheck<'_>) -> Result<RootReading, DataError> {
        let env = &self.inputs.env;
        let worktree_root = worktree_root(&self.inputs)?;
        let contexts = ContextDirResolver::from_env(env)?;
        let mut found = Collector {
            entries: Vec::new(),
            worktree_root: worktree_root.to_path_buf(),
        };
        // Runs whose state was seen, finished or not.
        let mut located = BTreeSet::new();

        let checkouts = state_checkouts(&self.inputs)?;
        for root in &checkouts {
            check()?;
            for (path, state) in WorkflowStateStore::list_states(root)? {
                located.insert(state.invocation_id);
                if !state.is_finished() {
                    found.unfinished(&path, Some(root), &state)?;
                }
            }
        }

        // Named projects: <project>/<root hash>/<revision>/.awman/workflows.
        for project in directories(&data_home(env)?.join("project-workflow-state"))? {
            for run_root in directories(&project)? {
                check()?;
                let checkout = checkouts.iter().find(|root| {
                    run_root.file_name().and_then(|n| n.to_str()) == Some(&state_root_key(root))
                });
                for revision in directories(&run_root)? {
                    for (path, state) in WorkflowStateStore::list_states(&revision)? {
                        located.insert(state.invocation_id);
                        if !state.is_finished() {
                            found.unfinished(&path, checkout.map(PathBuf::as_path), &state)?;
                        }
                    }
                }
            }
        }

        // API commands with a cancelled teardown still to finish.
        let api = ApiPaths::from_env(env)?;
        for session in directories(&api.sessions_dir())? {
            for command in directories(&session.join("commands"))? {
                check()?;
                let (Some(session), Some(command)) = (name(&session), name(&command)) else {
                    continue;
                };
                let snapshot = api.command_workflow_state_path(session, command);
                let state = WorkflowStateStore::read_state_path(&snapshot)?;
                let Some(cleanup) = api.read_command_cleanup(session, command)? else {
                    if let Some(state) = state.filter(|s| !s.is_finished()) {
                        found.unfinished(&snapshot, None, &state)?;
                    }
                    continue;
                };
                let owner = format!("command {command}, whose teardown is not finished");
                found.entries.push(RootEntry::new(
                    SOURCE,
                    RootKind::Image,
                    [cleanup.image.clone()],
                    &owner,
                ));
                found.checkout(&cleanup.workdir, &owner);
                found.checkout(&cleanup.mount_path, &owner);
                if let Some(state) = state {
                    found.unfinished(&cleanup.workdir, None, &state)?;
                }
            }
        }

        // Where each run said it keeps its state.
        let owned = owned_state_roots(&self.inputs)?;
        for run in contexts.workflow_run_ids()? {
            check()?;
            use crate::data::context::RunState;
            let held = match contexts.workflow_run_record(run)? {
                Some(record) => match record.state(&owned) {
                    RunState::Absent | RunState::Finished => None,
                    RunState::Unfinished { workflow } => {
                        found.checkout(
                            &record.state_root,
                            &format!("unfinished workflow {workflow}"),
                        );
                        Some(format!("unfinished workflow {workflow}"))
                    }
                    RunState::Unknown { reason } => Some(format!("a workflow run: {reason}")),
                },
                None if located.contains(&run) => None,
                None => {
                    Some("a workflow run that did not record where it keeps its state".to_string())
                }
            };
            if let Some(owner) = held {
                found.entries.push(RootEntry::new(
                    SOURCE,
                    RootKind::WorkflowRun,
                    [run.to_string()],
                    owner,
                ));
            }
        }
        Ok(RootReading {
            entries: found.entries,
            unknown_kinds: Vec::new(),
        })
    }
}

/// Directories only awman writes: a state root that is gone from one of them
/// was removed, not unmounted.
pub(crate) fn owned_state_roots(inputs: &RootInputs) -> Result<Vec<PathBuf>, DataError> {
    Ok(vec![
        worktree_root(inputs)?.to_path_buf(),
        data_home(&inputs.env)?.to_path_buf(),
    ])
}

/// How `project_state_root` names a run root's directory.
fn state_root_key(root: &Path) -> String {
    crate::data::fs::hash::sha256_hex(root.to_string_lossy().as_bytes())[..16].to_string()
}

fn name(path: &Path) -> Option<&str> {
    path.file_name().and_then(|n| n.to_str())
}
