//! `HostAgentPinger` — the only type in awman that may execute an agent
//! binary on the developer's host machine.
//!
//! `aspec/architecture/security.md` §Guidance forbids running a code
//! assistant on the host, with one sanctioned exception: the ready-check
//! ping for a first-party agent or the optional `[ping]` command of an
//! approved custom definition. Its purpose is to make the host agent rotate its own
//! credential (and, during `awman ready`, to prove it is installed and
//! authenticated). Before WI 0114 F-38 that exception was a pair of bare
//! `pub async fn`s callable from any module. It is now this one type, so the
//! audit question "who can spawn an agent on the host?" has a single answer:
//! whoever holds a `HostAgentPinger`. Today that is `ReadyEngine` and
//! `CredentialRefreshMonitor`, and nobody else. The monitor registers only
//! first-party credential specifications; custom pings run only during ready.
//!
//! What the ping does is unchanged and deliberately narrow: the prompt comes
//! only from the hardcoded [`GREETINGS`] table, the argv is fixed per agent
//! by `AgentDefinition::ping_command`. The `ResolvedAgent` argument proves
//! custom argv from `[ping]` passed the registry's approval check.
//! First-party pings pin a cheapest model where known. No `run.env` or
//! `auth.env` from a custom definition is applied to the host process.
//! The process runs in a dedicated empty 0700 directory OUTSIDE the
//! repository — never the repo cwd — so a real code assistant launched this
//! way cannot discover repository instructions or content. First-party
//! executable selection separately excludes canonical checkout locations
//! (INV-8, BLOCKING-2).

use crate::engine::agent::{AgentDefinition, ResolvedAgent};
use crate::engine::auth::credential::{HostRefreshAction, RefreshableCredentialSpec};

pub const GREETINGS: [&str; 50] = [
    "Hello",
    "Hi there",
    "Hey",
    "Greetings",
    "Good day",
    "Howdy",
    "Salutations",
    "How are you",
    "Good morning",
    "Good afternoon",
    "Good evening",
    "Hi",
    "Hey there",
    "Ahoy",
    "Yo",
    "Hello there",
    "Hiya",
    "How's it going",
    "How do you do",
    "Pleased to meet you",
    "Nice to meet you",
    "How are things",
    "What's new",
    "How have you been",
    "Welcome",
    "Aloha",
    "Bonjour",
    "Ciao",
    "Hola",
    "Namaste",
    "Howdy partner",
    "Top of the morning to you",
    "What's happening",
    "How goes it",
    "How's everything",
    "How's life",
    "Well hello",
    "Hey friend",
    "Good to see you",
    "Hello friend",
    "Greetings and salutations",
    "Hey buddy",
    "Sup",
    "What's up",
    "Long time no see",
    "Rise and shine",
    "How's your day going",
    "Hope you're doing well",
    "Great to hear from you",
    "Glad you're here",
];

pub fn select_random_greeting() -> &'static str {
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    GREETINGS[(secs % GREETINGS.len() as u64) as usize]
}

/// Result of the sanctioned host-side agent ping.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LocalAgentPingResult {
    /// The agent replied. The greeting and response are the two lines that
    /// the ready phase reports to its frontend.
    Ok {
        greeting: String,
        response: String,
    },
    /// The agent ran but exited unsuccessfully, usually because it is not
    /// authenticated.
    Error,
    NotInstalled,
    /// An executable was found, but its canonical location is checkout-controlled.
    RefusedInsideCheckout,
    CouldNotRun,
    TimedOut,
}

/// Ready-only ping seam. Production uses the sanctioned `HostAgentPinger`;
/// tests inject a fixed result without starting an agent executable.
#[async_trait::async_trait]
pub trait ReadyHostPing: Send + Sync {
    async fn ping(&self, def: &ResolvedAgent) -> LocalAgentPingResult;
}

#[async_trait::async_trait]
impl ReadyHostPing for HostAgentPinger {
    async fn ping(&self, def: &ResolvedAgent) -> LocalAgentPingResult {
        HostAgentPinger::ping(self, def).await
    }
}

/// Result of trying to make the host agent rotate its credential.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HostRefreshOutcome {
    /// The credential expiry advanced after the sanctioned ping.
    Advanced { expires_at: std::time::SystemTime },
    /// The ping completed, but the host credential did not advance. The
    /// existing last-known-good credential remains usable until it expires.
    NotAdvanced { remediation: String },
    /// The sanctioned ping itself failed.
    PingFailed { result: LocalAgentPingResult },
}

const HOST_REFRESH_REMEDIATION: &str = "run `claude` on the host / check login";

/// The credential-refresh bound on a sanctioned ping (security.md).
const REFRESH_PING_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(60);

/// A sanctioned ping's result, or proof that it was cancelled. A cancelled
/// ping's child has already been killed and reaped when this is returned.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum PingRun {
    Completed(LocalAgentPingResult),
    Cancelled,
}

enum ChildRun {
    Exited { success: bool, stdout: Vec<u8> },
    TimedOut,
    Cancelled,
    NotFound,
    CouldNotRun,
}

/// Spawn `command` (argv only, no stdin, stderr discarded) and wait for it
/// under `timeout` and an optional cancellation token. On timeout or
/// cancellation the child is killed AND reaped before this returns, so a
/// caller holding a source lock never releases it with a host child still
/// running. Stdout collection shares the same deadline: a grandchild holding
/// the pipe cannot extend the bound.
async fn run_reaped(
    mut command: tokio::process::Command,
    timeout: std::time::Duration,
    cancel: Option<&tokio_util::sync::CancellationToken>,
) -> ChildRun {
    use std::process::Stdio;
    command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    #[cfg(unix)]
    command.process_group(0);
    let deadline = tokio::time::Instant::now() + timeout;
    let mut child = match command.spawn() {
        Ok(child) => child,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return ChildRun::NotFound,
        Err(_) => return ChildRun::CouldNotRun,
    };
    // Include descendants, even if the parent exits while a child holds stdout.
    #[cfg(unix)]
    struct PingGroup(nix::unistd::Pid);
    #[cfg(unix)]
    impl Drop for PingGroup {
        fn drop(&mut self) {
            let _ = nix::sys::signal::killpg(self.0, nix::sys::signal::Signal::SIGKILL);
        }
    }
    #[cfg(unix)]
    let group = PingGroup(nix::unistd::Pid::from_raw(child.id().unwrap() as i32));
    let stdout = child.stdout.take();
    // Bound retained output and avoid a detached reader on future drop.
    let reader = async move {
        use tokio::io::AsyncReadExt;
        let mut reply = Vec::new();
        if let Some(mut out) = stdout {
            let mut chunk = [0; 4096];
            loop {
                match out.read(&mut chunk).await {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        let keep = n.min(8192_usize.saturating_sub(reply.len()));
                        reply.extend_from_slice(&chunk[..keep]);
                    }
                }
            }
        }
        reply
    };
    let cancelled = async {
        match cancel {
            Some(token) => token.cancelled().await,
            None => std::future::pending::<()>().await,
        }
    };
    let result = {
        let completed = async {
            let (status, stdout) = tokio::join!(child.wait(), reader);
            match status {
                Ok(status) => ChildRun::Exited {
                    success: status.success(),
                    stdout,
                },
                Err(_) => ChildRun::CouldNotRun,
            }
        };
        tokio::select! {
            biased;
            _ = cancelled => ChildRun::Cancelled,
            result = completed => result,
            _ = tokio::time::sleep_until(deadline) => ChildRun::TimedOut,
        }
    };
    #[cfg(unix)]
    drop(group);
    if !matches!(result, ChildRun::Exited { .. }) {
        let _ = child.start_kill();
        let _ = child.wait().await;
    }
    result
}

/// The one type permitted to execute an agent binary on the host.
///
/// The environment and checkout exclusions travel with this named capability.
/// `ReadyEngine` holds one;
/// `CredentialRefreshMonitor` holds one. A new holder is a security review.
#[derive(Debug, Clone, Default)]
pub struct HostAgentPinger {
    env: Option<crate::data::config::env::EnvSnapshot>,
    checkout_roots: Vec<std::path::PathBuf>,
}

impl HostAgentPinger {
    pub fn new() -> Self {
        Self::with_env(crate::engine::host_cli::process_env())
    }
    pub fn with_env(env: crate::data::config::env::EnvSnapshot) -> Self {
        Self {
            env: Some(env.clone()),
            checkout_roots: if env.cwd()
                != env
                    .home_dir()
                    .as_deref()
                    .unwrap_or(std::path::Path::new("/"))
                && env.cwd().parent().is_some()
            {
                vec![env.cwd().to_path_buf()]
            } else {
                Vec::new()
            },
        }
    }

    pub fn with_checkout_roots(mut self, roots: Vec<std::path::PathBuf>) -> Self {
        self.checkout_roots = roots;
        self
    }

    /// Build the fixed `(command, argv)` for the sanctioned host ping. Pure
    /// and side-effect free so it can be asserted in tests (INV-8). The
    /// prompt is drawn only from the hardcoded [`GREETINGS`] table and, for
    /// first-party agents where a cheapest-model flag is known, the cheapest
    /// model is pinned so the ready-check refresh never bills a premium model
    /// (security.md §Guidance).
    ///
    /// `None` when the definition declares no host ping. There is no
    /// catch-all: an unknown name never reaches here, because
    /// `AgentRegistry::resolve` already failed with `UnknownAgent`, so no argv
    /// is ever invented for an agent.
    pub(crate) fn ping_command(
        def: &AgentDefinition,
        greeting: &str,
    ) -> Option<(String, Vec<String>)> {
        def.ping_command(greeting)
    }

    /// The one host-side agent execution permitted to awman.
    ///
    /// Keep this invocation deliberately narrow: the prompt comes only from
    /// the hardcoded [`GREETINGS`] table, the command arguments are fixed per
    /// agent, and — crucially — the process runs in a dedicated empty
    /// directory OUTSIDE the repository (never the repo cwd), so a real code
    /// assistant launched this way cannot discover repository instructions or
    /// content, and a repo-planted `./claude` cannot be picked up via a
    /// relative lookup (INV-8, BLOCKING-2). Both `awman ready` and the
    /// credential refresh monitor reach the host through this method.
    pub async fn ping(&self, def: &ResolvedAgent) -> LocalAgentPingResult {
        match self.run_ping(def, REFRESH_PING_TIMEOUT, None).await {
            PingRun::Completed(result) => result,
            // Unreachable without a token; never reported as authenticated.
            PingRun::Cancelled => LocalAgentPingResult::CouldNotRun,
        }
    }

    async fn run_ping(
        &self,
        def: &ResolvedAgent,
        timeout: std::time::Duration,
        cancel: Option<&tokio_util::sync::CancellationToken>,
    ) -> PingRun {
        let greeting = select_random_greeting();
        // A definition without a host ping spawns nothing; callers check
        // `def.ping_argv.is_none()` first and report the step `Skipped`.
        let Some((cmd, args)) = Self::ping_command(def, greeting) else {
            return PingRun::Completed(LocalAgentPingResult::CouldNotRun);
        };

        let snapshot = self
            .env
            .clone()
            .unwrap_or_else(crate::engine::host_cli::process_env);
        // Run in a fresh empty 0700 directory so the host agent inherits no
        // repository as its working directory. A dedicated TempDir is
        // required: a shared system temp directory is not empty or private.
        let scratch_root = snapshot
            .get("TMPDIR")
            .map(std::path::PathBuf::from)
            .unwrap_or_else(std::env::temp_dir);
        let Ok(scratch) = tempfile::Builder::new()
            .prefix("awman-ready-ping-")
            .tempdir_in(scratch_root)
        else {
            return PingRun::Completed(LocalAgentPingResult::CouldNotRun);
        };
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            if std::fs::set_permissions(scratch.path(), std::fs::Permissions::from_mode(0o700))
                .is_err()
            {
                return PingRun::Completed(LocalAgentPingResult::CouldNotRun);
            }
        }

        // TMPDIR can itself be checkout-controlled. Privacy/emptiness does
        // not make a directory outside the checkout or its linked worktrees.
        let Ok(excluded) =
            super::installed_program::exclusions(snapshot.cwd(), &self.checkout_roots)
        else {
            return PingRun::Completed(LocalAgentPingResult::CouldNotRun);
        };
        let Ok(scratch_path) = scratch.path().canonicalize() else {
            return PingRun::Completed(LocalAgentPingResult::CouldNotRun);
        };
        if excluded.iter().any(|root| scratch_path.starts_with(root)) {
            return PingRun::Completed(LocalAgentPingResult::RefusedInsideCheckout);
        }
        let program = if def.is_custom() {
            // Custom approval is separate from installed first-party selection.
            // The registry pins the approved canonical path.
            let Some(program) = def.approved_ping_program() else {
                return PingRun::Completed(LocalAgentPingResult::NotInstalled);
            };
            program.to_path_buf()
        } else {
            use super::installed_program::{resolve, ResolveError};
            let failed = |result| PingRun::Completed(result);
            match resolve(&snapshot, &cmd, &self.checkout_roots) {
                Ok(program) => program,
                Err(ResolveError::NotInstalled) => {
                    return failed(LocalAgentPingResult::NotInstalled);
                }
                Err(ResolveError::InsideCheckout) => {
                    return failed(LocalAgentPingResult::RefusedInsideCheckout);
                }
                Err(ResolveError::CouldNotValidate) => {
                    return failed(LocalAgentPingResult::CouldNotRun);
                }
            }
        };
        let Ok(path) = super::installed_program::child_path(&snapshot, &self.checkout_roots) else {
            return PingRun::Completed(LocalAgentPingResult::CouldNotRun);
        };
        let mut command = tokio::process::Command::new(program);
        command
            .env_clear()
            .envs(snapshot.spawn_env())
            .env("PATH", path);
        command
            .args(&args)
            .current_dir(scratch.path())
            .kill_on_drop(true);
        // The scratch directory outlives the child: `run_reaped` returns only
        // after the child has exited or been killed and reaped.
        match run_reaped(command, timeout, cancel).await {
            ChildRun::Exited {
                success: true,
                stdout,
            } => {
                let response = String::from_utf8_lossy(&stdout)
                    .lines()
                    .next()
                    .unwrap_or("")
                    .to_string();
                PingRun::Completed(LocalAgentPingResult::Ok {
                    greeting: greeting.to_string(),
                    response,
                })
            }
            ChildRun::Exited { success: false, .. } => {
                PingRun::Completed(LocalAgentPingResult::Error)
            }
            ChildRun::TimedOut => PingRun::Completed(LocalAgentPingResult::TimedOut),
            ChildRun::NotFound => PingRun::Completed(LocalAgentPingResult::NotInstalled),
            ChildRun::CouldNotRun => PingRun::Completed(LocalAgentPingResult::CouldNotRun),
            ChildRun::Cancelled => PingRun::Cancelled,
        }
    }

    /// The home directory host pings run with. The rejection check uses it to
    /// decide whether the bound source is the store a host agent itself
    /// maintains (and could therefore repair). Never a credential path.
    pub(crate) fn home_dir(&self) -> Option<std::path::PathBuf> {
        self.env
            .clone()
            .unwrap_or_else(crate::engine::host_cli::process_env)
            .home_dir()
    }

    /// A fixed native-store ping cannot safely honor credential/provider or
    /// profile overrides inherited from the host. An owner proving the task's
    /// auth mode does not prove the ping's separate environment uses it too.
    pub(crate) fn uses_native_oauth_source(&self) -> bool {
        let snapshot = self
            .env
            .clone()
            .unwrap_or_else(crate::engine::host_cli::process_env);
        let uses_native = snapshot.spawn_env().all(|(name, value)| {
            let name = name.to_string_lossy();
            let name = if cfg!(windows) {
                name.to_ascii_uppercase()
            } else {
                name.into_owned()
            };
            value.is_empty()
                || !(name.starts_with("ANTHROPIC_")
                    || name.starts_with("CLAUDE_CODE_USE_")
                    || matches!(
                        name.as_str(),
                        "CLAUDE_CODE_OAUTH_TOKEN" | "CLAUDE_CONFIG_DIR"
                    ))
        });
        uses_native
    }

    /// Trigger (d) of `security.md`: the bounded host check for a current root
    /// auth block on a live owned execution. It runs the SAME fixed ping as the
    /// other triggers (hardcoded greeting, validated installed first-party
    /// executable, argv only, private empty cwd, 60 s bound) and kills and
    /// reaps the child on timeout or cancellation before returning.
    ///
    /// This method performs no credential read and decides nothing: the
    /// caller (the refresh monitor) holds the source lock, establishes
    /// eligibility (first-party OAuth, awman refresh owner, no-tools
    /// qualification, backoff) and verifies the result by a post-read. A
    /// custom definition is refused even if it declares `[ping]`.
    pub(crate) async fn rejection_check(
        &self,
        spec: &RefreshableCredentialSpec,
        cancel: &tokio_util::sync::CancellationToken,
    ) -> PingRun {
        let HostRefreshAction::ReadyCheckPing { agent } = (spec.host_refresh)();
        if !crate::engine::agent::first_party::is_first_party(agent) {
            return PingRun::Completed(LocalAgentPingResult::CouldNotRun);
        }
        let Ok(name) = crate::data::session::AgentName::new(agent) else {
            return PingRun::Completed(LocalAgentPingResult::CouldNotRun);
        };
        let Ok(def) = crate::engine::agent::AgentRegistry::resolve(
            &self
                .env
                .clone()
                .unwrap_or_else(crate::engine::host_cli::process_env),
            &name,
            None,
        ) else {
            return PingRun::Completed(LocalAgentPingResult::CouldNotRun);
        };
        // Custom `[ping]` stays full-ready-only (trigger (a)).
        if def.is_custom() {
            return PingRun::Completed(LocalAgentPingResult::CouldNotRun);
        }
        if cancel.is_cancelled() {
            return PingRun::Cancelled;
        }
        self.run_ping(&def, REFRESH_PING_TIMEOUT, Some(cancel))
            .await
    }

    /// Run a descriptor's host refresh action and verify that its
    /// credential's expiry actually advanced. A stale or unreadable
    /// post-refresh credential is reported as a warning outcome so callers
    /// can retain the last-known-good file; it is never promoted to an
    /// engine error.
    pub async fn refresh_credential(
        &self,
        spec: &RefreshableCredentialSpec,
        binding: &crate::engine::auth::credential::CredentialBinding,
    ) -> HostRefreshOutcome {
        let source = binding.source_for(spec);
        let before = match (spec.read)(&source) {
            Ok(snapshot) => (spec.expiry)(&snapshot),
            Err(reason) => {
                tracing::warn!(
                    agent = spec.agent,
                    reason = %reason,
                    "could not read host credential before refresh"
                );
                return HostRefreshOutcome::NotAdvanced {
                    remediation: HOST_REFRESH_REMEDIATION.to_string(),
                };
            }
        };

        let ping_result = match (spec.host_refresh)() {
            HostRefreshAction::ReadyCheckPing { agent } => {
                // Credential refresh is first-party only: a refreshable spec
                // exists for no custom agent, so the monitor never pings one.
                if !crate::engine::agent::first_party::is_first_party(agent) {
                    return HostRefreshOutcome::PingFailed {
                        result: LocalAgentPingResult::CouldNotRun,
                    };
                }
                let Ok(name) = crate::data::session::AgentName::new(agent) else {
                    return HostRefreshOutcome::PingFailed {
                        result: LocalAgentPingResult::CouldNotRun,
                    };
                };
                let Ok(def) = crate::engine::agent::AgentRegistry::resolve(
                    &self
                        .env
                        .clone()
                        .unwrap_or_else(crate::engine::host_cli::process_env),
                    &name,
                    None,
                ) else {
                    return HostRefreshOutcome::PingFailed {
                        result: LocalAgentPingResult::CouldNotRun,
                    };
                };
                self.ping(&def).await
            }
        };
        if !matches!(&ping_result, LocalAgentPingResult::Ok { .. }) {
            return HostRefreshOutcome::PingFailed {
                result: ping_result,
            };
        }

        let after = match (spec.read)(&source) {
            Ok(snapshot) => (spec.expiry)(&snapshot),
            Err(reason) => {
                tracing::warn!(
                    agent = spec.agent,
                    reason = %reason,
                    "could not read host credential after refresh"
                );
                return HostRefreshOutcome::NotAdvanced {
                    remediation: HOST_REFRESH_REMEDIATION.to_string(),
                };
            }
        };

        match (before, after) {
            (Some(before), Some(after)) if after > before => {
                HostRefreshOutcome::Advanced { expires_at: after }
            }
            _ => {
                tracing::warn!(
                    agent = spec.agent,
                    remediation = HOST_REFRESH_REMEDIATION,
                    "host credential expiry did not advance after refresh"
                );
                HostRefreshOutcome::NotAdvanced {
                    remediation: HOST_REFRESH_REMEDIATION.to_string(),
                }
            }
        }
    }
}
