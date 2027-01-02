//! `BackgroundContainer` — a long-running container that accepts `exec` calls.
//!
//! Used by setup and teardown phases to run sequential shell commands inside a
//! single container instance. The container is started with an idle entrypoint
//! (`sleep infinity`) and kept alive for the duration of the phase.

use std::collections::HashMap;
use std::io::BufRead;
use std::path::Path;
use std::process::Stdio;
use std::sync::Arc;

use crate::data::config::builtin_launch::BuiltinLaunchSettings;
use crate::engine::agent_runtime::background::{AgentExec, ExecOutput};
use crate::engine::auth::redaction::RedactionSet;
use crate::engine::container::backend::ContainerBackend;
use crate::engine::container::options::OverlaySpec;
use crate::engine::container::process::ContainerCli;
use crate::engine::error::EngineError;

/// One command executed inside an existing background container.
#[derive(Debug, Clone, Copy)]
pub struct BackgroundExecRequest<'a> {
    pub id: &'a str,
    pub command: &'a str,
    pub working_dir: &'a str,
    pub env: Option<&'a HashMap<String, String>>,
    pub private_stdin: Option<&'a crate::data::secret::SecretString>,
}

/// An idle setup/teardown container with per-session builtin settings.
#[derive(Clone, Copy)]
pub struct BackgroundLaunchRequest<'a> {
    /// Ownership of the phase's private publication metadata, if present.
    pub private_git: Option<&'a Arc<crate::engine::git::remote_push::RemotePushGit>>,
    /// Caller-owned labels applied atomically at creation, including fixture ownership.
    pub labels: &'a [(String, String)],
    pub secret_env: &'a [(String, crate::engine::auth::credential::SecretString)],
    /// Explicit ownership name, when the caller needs restart discovery.
    pub name: Option<&'a str>,
    /// The project's base image.
    pub image: &'a str,
    /// The workspace, mounted read-write at its own path.
    pub workdir: &'a Path,
    /// Host-resolved `env()` overlay values, passed through by name.
    pub env: &'a HashMap<String, String>,
    /// awman's own non-secret settings (workflow prerequisite grant config),
    /// set as `KEY=VALUE` container literals that win over `env` and any
    /// per-exec step `env` of the same name. See
    /// [`PhaseStepContainerSpec::literal_env`](super::phase_step::PhaseStepContainerSpec::literal_env).
    pub literal_env: &'a HashMap<String, String>,
    /// The phase's resolved overlays.
    pub overlays: &'a [OverlaySpec],
    /// The launching session's builtin launch settings (from
    /// `AgentEngine::builtin_launch_settings`). Only the builtin backend reads
    /// them, and it refuses to start without them; every other backend
    /// ignores them.
    pub builtin_launch: Option<&'a BuiltinLaunchSettings>,
    /// Make `host.awman.internal` resolve (from
    /// `AgentEngine::host_access_requested`).
    pub host_access: bool,
}

impl std::fmt::Debug for BackgroundLaunchRequest<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BackgroundLaunchRequest")
            .field("image", &self.image)
            .field("workdir", &self.workdir)
            .field("env_names", &self.env.keys().collect::<Vec<_>>())
            .field("literal_env", &self.literal_env)
            .field("secret_env", &self.secret_env)
            .finish_non_exhaustive()
    }
}

/// A running background container that accepts `exec` calls.
///
/// Created by `ContainerRuntime::launch_background`. Must be explicitly killed
/// via `kill()` when the phase is complete. Implements `Drop` as a safety net
/// for best-effort cleanup.
pub struct BackgroundContainer {
    private_git: Vec<crate::engine::git::remote_push::PrivateGitMount>,
    container_id: String,
    backend: Arc<dyn ContainerBackend>,
    working_dir: String,
    redaction: RedactionSet,
    killed: bool,
}

impl BackgroundContainer {
    pub(super) fn new(
        container_id: String,
        backend: Arc<dyn ContainerBackend>,
        working_dir: String,
        private_git: Vec<crate::engine::git::remote_push::PrivateGitMount>,
        redaction: RedactionSet,
    ) -> Self {
        Self {
            redaction,
            private_git,
            container_id,
            backend,
            working_dir,
            killed: false,
        }
    }

    /// Execute a shell command inside the running container. Routes through
    /// the backend so a future runtime with diverging exec syntax can override.
    pub fn exec(
        &self,
        command: &str,
        env: Option<&HashMap<String, String>>,
    ) -> Result<ExecOutput, EngineError> {
        self.redacted(self.backend.exec_in_background(
            &self.container_id,
            command,
            &self.working_dir,
            env,
        ))
    }

    /// Without the secret values this container was given.
    fn redacted(&self, result: Result<ExecOutput, EngineError>) -> Result<ExecOutput, EngineError> {
        let clean = |text: String| self.redaction.redact(&text);
        match result {
            Ok(output) => Ok(ExecOutput {
                stdout: clean(output.stdout),
                stderr: clean(output.stderr),
                ..output
            }),
            Err(EngineError::Container(text)) => Err(EngineError::Container(clean(text))),
            other => other,
        }
    }

    /// Stop and remove the background container. Must always be called, even if
    /// exec steps failed.
    pub fn kill(mut self) -> Result<(), EngineError> {
        self.do_kill()
    }

    fn do_kill(&mut self) -> Result<(), EngineError> {
        if self.killed {
            return Ok(());
        }
        self.killed = true;
        let result = self.backend.stop_and_remove(&self.container_id);
        if result.is_err() {
            for owned in &self.private_git {
                owned.preserve_for_unconfirmed_guest();
            }
        }
        result
    }

    pub fn container_id(&self) -> &str {
        &self.container_id
    }

    /// Seed a container-local credential cache without argv, env or disk delivery.
    pub fn seed_git_credentials(
        &self,
        seed: &crate::data::secret::SecretString,
    ) -> Result<(), EngineError> {
        let result = self.backend.exec_in_background_streaming(
            &BackgroundExecRequest {
                id: &self.container_id,
                command: crate::engine::git::credential_socket::SEED_CONTAINER_CACHE,
                working_dir: &self.working_dir,
                env: None,
                private_stdin: Some(seed),
            },
            &mut |_| {},
        )?;
        if result.exit_code != 0 {
            return Err(EngineError::Container(
                "could not initialize the session Git credential helper".into(),
            ));
        }
        Ok(())
    }
}

impl Drop for BackgroundContainer {
    fn drop(&mut self) {
        if !self.killed {
            if let Err(e) = self.do_kill() {
                tracing::warn!(
                    container_id = %self.container_id,
                    error = %e,
                    "failed to kill background container"
                );
            }
        }
    }
}

impl AgentExec for BackgroundContainer {
    fn exec(
        &self,
        command: &str,
        env: Option<&HashMap<String, String>>,
    ) -> Result<ExecOutput, EngineError> {
        // Delegates to the inherent method; inherent takes priority in method
        // resolution so this does not recurse.
        BackgroundContainer::exec(self, command, env)
    }

    fn exec_streaming(
        &self,
        command: &str,
        env: Option<&HashMap<String, String>>,
        on_line: &mut dyn FnMut(&str),
    ) -> Result<ExecOutput, EngineError> {
        self.redacted(self.backend.exec_in_background_streaming(
            &crate::engine::container::background::BackgroundExecRequest {
                id: &self.container_id,
                command,
                working_dir: &self.working_dir,
                env,
                private_stdin: None,
            },
            &mut |line| on_line(&self.redaction.redact(line)),
        ))
    }
}

// ─── Default backend implementations ─────────────────────────────────────────
//
// The Docker and Apple Containers CLIs share identical argv for these
// operations. Both backends' explicit `ContainerBackend` implementations
// delegate here with their own `ContainerCli`.

pub(super) fn default_exec_in_background(
    cli: ContainerCli,
    container_id: &str,
    command: &str,
    working_dir: &str,
    env: Option<&HashMap<String, String>>,
) -> Result<ExecOutput, EngineError> {
    let mut args = vec!["exec".to_string()];
    args.extend(["-w".to_string(), working_dir.to_string()]);

    // Unlike `the phase option builder`, this keeps the `KEY=VALUE` form.
    // The only values that reach here are step-declared workflow env
    // (`setup_step_to_shell`), which are literals from the repo's own workflow
    // file, never a host-supplied `env()` value. If a caller ever needs to pass
    // a host value through here, it must switch to the name-only form and set
    // the value on the spawned CLI child's environment the way
    // `the resolved background launch` does — argv is world-readable.
    if let Some(env_map) = env {
        for (k, v) in env_map {
            args.push("-e".to_string());
            args.push(format!("{k}={v}"));
        }
    }

    args.push(container_id.to_string());
    args.extend(["sh".to_string(), "-c".to_string(), command.to_string()]);

    let output = cli
        .command()
        .args(&args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .map_err(|e| {
            EngineError::Container(format!("exec in background container {container_id}: {e}"))
        })?;

    let exit_code = output.status.code().unwrap_or(-1);
    Ok(ExecOutput {
        stdout: String::from_utf8_lossy(&output.stdout).to_string(),
        stderr: String::from_utf8_lossy(&output.stderr).to_string(),
        exit_code,
    })
}

pub(super) fn default_exec_in_background_streaming(
    cli: ContainerCli,
    request: &BackgroundExecRequest<'_>,
    on_line: &mut dyn FnMut(&str),
) -> Result<ExecOutput, EngineError> {
    let BackgroundExecRequest {
        id: container_id,
        command,
        working_dir,
        env,
        private_stdin,
    } = *request;
    let mut args = vec!["exec".to_string()];
    if private_stdin.is_some() {
        args.push("-i".into());
    }
    args.extend(["-w".to_string(), working_dir.to_string()]);

    // Unlike `the phase option builder`, this keeps the `KEY=VALUE` form.
    // The only values that reach here are step-declared workflow env
    // (`setup_step_to_shell`), which are literals from the repo's own workflow
    // file, never a host-supplied `env()` value. If a caller ever needs to pass
    // a host value through here, it must switch to the name-only form and set
    // the value on the spawned CLI child's environment the way
    // `the resolved background launch` does — argv is world-readable.
    if let Some(env_map) = env {
        for (k, v) in env_map {
            args.push("-e".to_string());
            args.push(format!("{k}={v}"));
        }
    }

    args.push(container_id.to_string());
    args.extend(["sh".to_string(), "-c".to_string(), command.to_string()]);

    let mut child = cli
        .command()
        .args(&args)
        .stdin(if private_stdin.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| {
            EngineError::Container(format!("exec in background container {container_id}: {e}"))
        })?;

    // Write concurrently with draining output so a runtime cannot deadlock on
    // full pipes. No PTY: credentials cannot be echoed by terminal line discipline.
    let writer = private_stdin.map(|secret| {
        let bytes = secret.clone();
        let mut input = child.stdin.take().expect("piped private stdin");
        std::thread::spawn(move || std::io::Write::write_all(&mut input, bytes.expose().as_bytes()))
    });

    let stdout_pipe = child.stdout.take();
    let stderr_pipe = child.stderr.take();

    let stderr_thread = std::thread::spawn(move || {
        let mut stderr_buf = String::new();
        if let Some(pipe) = stderr_pipe {
            let reader = std::io::BufReader::new(pipe);
            for line in reader.lines() {
                match line {
                    Ok(l) => {
                        stderr_buf.push_str(&l);
                        stderr_buf.push('\n');
                    }
                    Err(_) => break,
                }
            }
        }
        stderr_buf
    });

    let mut stdout_buf = String::new();
    if let Some(pipe) = stdout_pipe {
        let reader = std::io::BufReader::new(pipe);
        for line in reader.lines() {
            match line {
                Ok(l) => {
                    on_line(&l);
                    stdout_buf.push_str(&l);
                    stdout_buf.push('\n');
                }
                Err(_) => break,
            }
        }
    }

    let stderr_buf = stderr_thread.join().unwrap_or_default();
    for line in stderr_buf.lines() {
        on_line(line);
    }

    let status = child.wait().map_err(|e| {
        EngineError::Container(format!(
            "waiting for exec in background container {container_id}: {e}"
        ))
    })?;
    if let Some(writer) = writer {
        writer
            .join()
            .map_err(|_| EngineError::Container("private stdin writer failed".into()))?
            .map_err(|_| EngineError::Container("private stdin delivery failed".into()))?;
    }

    let exit_code = status.code().unwrap_or(-1);
    Ok(ExecOutput {
        stdout: stdout_buf,
        stderr: stderr_buf,
        exit_code,
    })
}

/// Shared Docker/Apple translation with the exact same validator and mount argv as agents.
pub(super) fn default_start_project_background(
    cli: ContainerCli,
    mut options: super::options::ResolvedContainerOptions,
) -> Result<String, EngineError> {
    use super::options::{ContainerName, Entrypoint};
    if let Some(view) = &options.project_workspace {
        options.validate_project_workspace(view)?;
    }
    options.validate_read_only_workspace()?;
    let name = options
        .name
        .clone()
        .unwrap_or_else(|| ContainerName::new(super::naming::generate_container_name()));
    let image = options
        .image
        .as_ref()
        .ok_or_else(|| EngineError::MissingRequiredOption("Image".into()))?;
    // A background phase must stay alive for exec even when the image has
    // its own ENTRYPOINT (e.g. alpine/git). The run builder places command
    // arguments after the image, so override the executable explicitly.
    options.entrypoint = Some(Entrypoint::new(["infinity"]));
    let cli = options
        .host_env
        .as_ref()
        .map(|e| cli.clone().in_env(e.clone()))
        .unwrap_or(cli);
    options.network = (cli.network)(&cli)?;
    let mut argv = super::docker::build_run_argv(&name, image, &options)?;
    argv.splice(1..1, ["-d".into(), "--entrypoint".into(), "sleep".into()]);
    let mut command = cli.command();
    command
        .args(argv)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    for (key, value) in &options.env_overrides {
        command.env(key, value.expose());
    }
    super::process::verify_mount_sources(&options)?;
    let output = command.output().map_err(|e| {
        if e.kind() == std::io::ErrorKind::NotFound {
            EngineError::ContainerRuntimeUnavailable {
                binary: cli.bin.into(),
            }
        } else {
            EngineError::Container(format!("spawn {} run -d: {e}", cli.bin))
        }
    })?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let network = options.network.as_deref();
        let about_network = network.is_some_and(|id| stderr.contains(id));
        if stderr.contains("No such image")
            || (stderr.contains("not found") && !about_network)
            || stderr.contains("pull access denied")
            || stderr.contains("manifest unknown")
        {
            return Err(EngineError::ContainerImageNotFound {
                image: image.0.clone(),
            });
        }
        return Err(EngineError::Container(format!(
            "failed to start background container: {}",
            stderr.trim()
        )));
    }
    let id = String::from_utf8_lossy(&output.stdout).trim().to_string();
    if id.is_empty() {
        return Err(EngineError::Container(
            "background launch returned no container id".into(),
        ));
    }
    // An excluded directory deleted between the recheck above and the
    // runtime's mount would have been recreated on the host as the mount
    // point. Compare again now that the mounts exist: a changed target ends
    // this container. Nothing in the checkout is removed.
    if let Err(error) = super::exclusion_mounts::verify_sources(&options.workspace_exclusions) {
        let _ = super::host_cli_backend::cli_stop_and_remove(
            &cli,
            &id,
            &crate::engine::agent_runtime::StopRequest::graceful(),
        );
        return Err(error);
    }
    Ok(id)
}
