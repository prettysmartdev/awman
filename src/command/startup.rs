//! Layer 2 startup orchestration for the interactive binary hosts.
//!
//! `Startup` owns the ordered transition from process facts to the session and
//! engine bundle a frontend consumes. Keeping that transition here prevents a
//! new frontend from accidentally opening `RepoConfig` before its legacy path
//! has been migrated.

use std::path::PathBuf;

use anyhow::{Context, Result};

use crate::command::dispatch::catalogue::CommandCatalogue;
use crate::command::dispatch::{CommandFrontend, Engines};
use crate::command::project::lease_reconcile::{LeaseReconciler, ProjectUseReconciler};
use crate::data::config::env::EnvSnapshot;
use crate::data::config::runtime::RuntimeSelection;
use crate::data::config::ConfigOverrides;
use crate::data::error::DataError;
use crate::data::session::{GitRootResolver, Session, SessionOpenOptions};
use crate::engine::container::ContainerRuntime;
use crate::engine::error::EngineError;
use crate::engine::git::GitEngine;

mod config_repair;

pub use config_repair::{
    RuntimeKindEdit, RuntimeKindRepair, RuntimeKindRepairOutcome, RUNTIME_KIND,
};

/// The fatal TUI modal's title for a removed runtime.
pub const RUNTIME_REMOVED_TITLE: &str = "Runtime Removed";

/// A fatal startup failure selected for frontend presentation.
pub struct RuntimeStartupFailure {
    pub error: crate::command::error::CommandError,
}

impl RuntimeStartupFailure {
    /// The modal title: a removed runtime is not a typo to correct.
    pub fn title(&self) -> &'static str {
        if self.is_runtime_removed() {
            RUNTIME_REMOVED_TITLE
        } else {
            "Invalid Runtime Configuration"
        }
    }

    fn is_runtime_removed(&self) -> bool {
        use crate::command::error::CommandError;
        let error = match &self.error {
            CommandError::Startup { source, .. } => source.as_ref(),
            error => error,
        };
        matches!(error, CommandError::Data(DataError::RetiredRuntime { .. }))
    }
}

/// How a frontend presents a failed [`Startup::run`]. Classified here so
/// `main.rs` only routes it.
pub enum StartupFailure {
    /// Config names a removed runtime. Fatal before any runtime exists: the
    /// CLI renders it as a config error, the bare TUI as a fatal modal that
    /// exits on acknowledgement. Never a fallback runtime.
    RuntimeRemoved(RuntimeStartupFailure),
    /// The configured runtime could not be detected or constructed.
    Engine(EngineError),
    /// A config file or override is invalid (usage-class, exit 2).
    Config(anyhow::Error),
    /// Anything else.
    Other(anyhow::Error),
}

impl StartupFailure {
    pub fn classify(error: anyhow::Error) -> Self {
        if error
            .downcast_ref::<DataError>()
            .is_some_and(|e| matches!(e, DataError::RetiredRuntime { .. }))
        {
            return Self::RuntimeRemoved(RuntimeStartupFailure {
                error: command_error(error),
            });
        }
        match error.downcast::<EngineError>() {
            Ok(error) => Self::Engine(error),
            Err(error) => {
                if error.downcast_ref::<DataError>().is_some_and(|e| {
                    matches!(e, DataError::ConfigParse { .. } | DataError::Other(_))
                }) {
                    Self::Config(error)
                } else {
                    Self::Other(error)
                }
            }
        }
    }
}

/// The command-aware startup coordinator for one binary invocation.
pub struct Startup {
    command_path: Vec<String>,
}

impl Startup {
    /// Create startup orchestration for the parsed command path.
    pub fn new(command_path: Vec<String>) -> Self {
        Self { command_path }
    }

    /// Return the catalogue-owned hint for a removed flag before clap parses.
    pub fn removed_flag_hint<I>(&self, args: I) -> Option<String>
    where
        I: IntoIterator<Item = String>,
    {
        CommandCatalogue::get().removed_flag_hint(args)
    }

    /// The configuration-only path: a global `config set|unset runtime.kind`
    /// is answered here, before [`Startup::run`] opens a session or
    /// constructs engines, so it can repair a global file that names a
    /// removed runtime without any runtime, daemon, host-agent ping or
    /// credential refresh. `None` for every other invocation (and always for
    /// the TUI, whose command path is empty).
    pub fn config_repair<F: CommandFrontend>(
        &self,
        frontend: &F,
        env: &EnvSnapshot,
    ) -> Option<Result<RuntimeKindRepairOutcome, crate::command::error::CommandError>> {
        let repair = RuntimeKindRepair::recognise(frontend, &self.command_path)?;
        Some(repair.run(env))
    }

    /// Perform ordered application startup for `working_dir` and `env`.
    pub fn run(&self, working_dir: PathBuf, env: EnvSnapshot) -> Result<StartupOutcome> {
        self.run_with_overrides(working_dir, env, ConfigOverrides::default())
    }

    /// [`Startup::run`] with `--set` overrides (already parsed against the key
    /// table) applied to the session's config.
    pub fn run_with_overrides(
        &self,
        working_dir: PathBuf,
        env: EnvSnapshot,
        overrides: ConfigOverrides,
    ) -> Result<StartupOutcome> {
        let messages = Vec::new();

        let path_refs: Vec<&str> = self.command_path.iter().map(String::as_str).collect();
        let git_engine = GitEngine::new();

        // Outside a Git repo the working directory stands in for the root.
        let (git_root, in_repo) = match git_engine.resolve(&working_dir) {
            Ok(root) => (root, true),
            Err(DataError::GitRootNotFound { .. }) => (working_dir.clone(), false),
            Err(other) => {
                return Err(anyhow::Error::new(other).context("failed to resolve git root"));
            }
        };

        let opts = SessionOpenOptions {
            env: Some(env),
            overrides: overrides.clone(),
            ..Default::default()
        };
        // Outside a Git repo the directory is not a repository: config scope
        // and `--repo` must not treat it as one.
        let mut session = if in_repo {
            Session::open_at_git_root(working_dir, git_root, opts)
        } else {
            Session::open_at_directory_root(git_root, opts)
        }
        .context("failed to open session")?;
        // A one-shot process has one known invocation repository. Bind its
        // allowed repo settings before constructing any process resource.
        // Multi-session TUI startup continues to bind global/env/startup only.
        let process_config = if self.command_path.is_empty() {
            Engines::resolve_process_config(session.env().clone(), overrides.clone())?
        } else {
            session.effective_config()
        };
        // Runtime and monitor use only the already resolved process config.
        // The session retains repository settings for each individual launch.
        // Inventory owns all probes. Keep the configured identity even if
        // the selected runtime cannot launch on this host.
        let inventory = path_refs == ["clean"];
        let (detected, fatal_runtime_error) = match process_config.runtime_selection() {
            Ok(RuntimeSelection::BuiltinExperimental) if inventory => (
                ContainerRuntime::builtin_inventory(process_config.env().clone()),
                None,
            ),
            Ok(RuntimeSelection::AppleContainers) if inventory => (
                ContainerRuntime::apple_handle(process_config.env().clone()),
                None,
            ),
            _ => Engines::detect_effective(CommandCatalogue::get(), &process_config, &path_refs)
                .map_err(|error| match error {
                    EngineError::UnknownRuntime { .. } => anyhow::Error::new(error),
                    other => anyhow::Error::new(other).context("failed to detect agent runtime"),
                })?,
        };
        // Opening the runtime may have upgraded the builtin state directory in
        // place; its notice is presented by the frontend that runs next.
        let notices = detected.take_notices();
        let engines = Engines::from_detected_with_config(detected, &session, &process_config)
            .context("failed to construct engines")?;
        // Crash recovery runs before the frontend can mutate project state.
        // Unsupported/unreachable runtime inspection leaves markers intact.
        if !inventory {
            if let Ok(projects) = crate::data::project::ProjectStore::from_env(session.env()) {
                if let Ok(reconciler) = LeaseReconciler::new(session.env(), engines.runtime.clone())
                {
                    for project in projects.discover().projects {
                        let _ = ProjectUseReconciler::reconcile(&reconciler, project.metadata.id);
                    }
                }
            }
        }
        engines.inherit_process_settings(&mut session)?;
        engines.validate_process_config(&session.effective_config())?;

        Ok(StartupOutcome::new(
            session,
            engines,
            fatal_runtime_error,
            messages,
            notices,
        ))
    }
}

/// The session, engines, and presentation data produced by [`Startup`].
pub struct StartupOutcome {
    pub session: Session,
    pub engines: Engines,
    pub fatal_runtime_error: Option<RuntimeStartupFailure>,
    messages: Vec<String>,
    notices: Vec<String>,
}

impl StartupOutcome {
    fn new(
        session: Session,
        engines: Engines,
        fatal_runtime_error: Option<RuntimeStartupFailure>,
        messages: Vec<String>,
        notices: Vec<String>,
    ) -> Self {
        Self {
            session,
            engines,
            fatal_runtime_error,
            messages,
            notices,
        }
    }

    /// Messages collected during startup in the order they must be presented.
    pub fn messages(&self) -> &[String] {
        &self.messages
    }

    /// One-line runtime notices (an in-place builtin state upgrade) for the
    /// frontend that runs next: stderr in command mode, the status area in
    /// the TUI. Never a prompt.
    pub fn notices(&self) -> &[String] {
        &self.notices
    }
}

/// Preserve the classified source beneath anyhow's startup context chain.
pub(crate) fn command_error(error: anyhow::Error) -> crate::command::error::CommandError {
    use crate::command::error::CommandError;
    let message = format!("{error:#}");
    let error = match error.downcast::<CommandError>() {
        Ok(error) => {
            return CommandError::Startup {
                message,
                source: Box::new(error),
            }
        }
        Err(error) => error,
    };
    let error = match error.downcast::<EngineError>() {
        Ok(error) => {
            return CommandError::Startup {
                message,
                source: Box::new(error.into()),
            }
        }
        Err(error) => error,
    };
    match error.downcast::<DataError>() {
        Ok(error) => CommandError::Startup {
            message,
            source: Box::new(error.into()),
        },
        Err(_) => CommandError::Other(message),
    }
}
