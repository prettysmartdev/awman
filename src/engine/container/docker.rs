//! Docker backend — `pub(super)`. Concrete type is invisible outside
//! `src/engine/container/`.
//!
//! Builds a `docker run` argv from `ResolvedContainerOptions`, spawns the
//! subprocess, and captures the exit code.
//!
//! All container I/O is mediated through the `AgentIo` channels
//! provided by the frontend. When the frontend provides PTY fields
//! (`initial_size`/`resize` are `Some`), the engine opens a PTY via
//! `portable-pty`. Otherwise it uses `Stdio::piped()`.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use crate::data::message::UserMessageSink;
use crate::engine::agent_runtime::background::ExecOutput;
use crate::engine::agent_runtime::{
    Capabilities, ImageImportRequest, ImportedImage, StopOutcome, StopRequest,
};
use crate::engine::container::runtime::CONTAINER_CAPABILITIES;
use crate::engine::container::{background, host_cli_backend};

use std::process::{Command, Stdio};

use crate::data::session::{AgentHandle, Session};
use crate::engine::agent_runtime::execution::{
    AgentExecution, AgentExitInfo, AgentHandlePreview, AgentInstance, AgentStats, ExecutionBackend,
};
use crate::engine::container::agent_argv::AgentArgv;
use crate::engine::container::backend::ContainerBackend;
use crate::engine::container::host_env_denylist::{is_host_terminal_var, scrub_run_env};
use crate::engine::container::options::{
    ContainerName, ImageRef, OverlayPermission, OverlaySpec, ResolvedContainerOptions,
};
use crate::engine::container::process::{ContainerCli, ContainerInstance};
use crate::engine::credential_refresh::register_container_leases;
use crate::engine::error::EngineError;

const AGENT_LIST_FORMAT: &str = "{{.ID}}\t{{.Names}}\t{{.Image}}\t{{.CreatedAt}}";

// The fixture overrides only listing calls on its own thread.
fn listing_command(cli: ContainerCli) -> Command {
    cli.command()
}

/// Query Docker once for each ownership route, then merge by id. The name
/// query keeps compatibility with legacy awman containers created before
/// the ownership label was added.
fn list_owned_containers(
    cli: ContainerCli,
    stopped: bool,
) -> Result<Vec<AgentHandle>, EngineError> {
    let mut handles = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for ownership_filter in ["label=awman=true", "name=awman-"] {
        let mut args = vec!["ps", "--no-trunc"];
        if stopped {
            args.push("-a");
        }
        args.extend(["--filter", ownership_filter]);
        if stopped {
            args.extend(["--filter", "status=exited", "--filter", "status=dead"]);
        }
        args.extend(["--format", AGENT_LIST_FORMAT]);
        let output = crate::engine::host_cli::checked_output(
            listing_command(cli.clone())
                .args(args)
                .stdout(Stdio::piped())
                .stderr(Stdio::null()),
            "docker",
            crate::engine::host_cli::CLI_TIMEOUT,
        )?;
        handles.extend(parse_agent_listing(&output.stdout, &mut seen));
    }
    Ok(handles)
}

/// Parse Docker's tab-separated rows for every agent listing. Incomplete
/// rows and rows without an id or name are malformed and ignored.
fn parse_agent_listing(
    output: &[u8],
    seen: &mut std::collections::HashSet<String>,
) -> Vec<AgentHandle> {
    let stdout = String::from_utf8_lossy(output);
    stdout
        .lines()
        .filter_map(|line| {
            let mut parts = line.splitn(4, '\t');
            let id = parts.next()?;
            let name = parts.next()?;
            let image_tag = parts.next()?;
            let created = parts.next()?;
            if id.is_empty() || name.is_empty() || !seen.insert(id.to_string()) {
                return None;
            }
            let started_at = chrono::DateTime::parse_from_str(created, "%Y-%m-%d %H:%M:%S %z %Z")
                .map(|dt| dt.with_timezone(&chrono::Utc))
                .unwrap_or_else(|error| {
                    tracing::warn!(container_id = id, created_at = created, %error,
                        "invalid Docker creation timestamp; using observation time");
                    chrono::Utc::now()
                });
            Some(AgentHandle {
                id: id.to_string(),
                image_tag: image_tag.to_string(),
                name: name.to_string(),
                started_at,
            })
        })
        .collect()
}

fn query_agent_listing(cli: ContainerCli, args: &[&str]) -> Result<Vec<AgentHandle>, EngineError> {
    let output = crate::engine::host_cli::checked_output(
        listing_command(cli.clone())
            .args(args)
            .stdout(Stdio::piped())
            .stderr(Stdio::null()),
        "docker",
        crate::engine::host_cli::CLI_TIMEOUT,
    )?;
    Ok(parse_agent_listing(
        &output.stdout,
        &mut std::collections::HashSet::new(),
    ))
}

/// The containers `filter` matches, in every state.
fn list_all_filtered(cli: ContainerCli, filter: &str) -> Result<Vec<AgentHandle>, EngineError> {
    query_agent_listing(
        cli,
        &[
            "ps",
            "-a",
            "--no-trunc",
            "--filter",
            filter,
            "--format",
            AGENT_LIST_FORMAT,
        ],
    )
}

/// [`ContainerCli::exists`] for Docker: any state, by full id or by name.
pub(super) fn container_exists(
    cli: &ContainerCli,
    id: &str,
    timeout: std::time::Duration,
) -> Result<bool, EngineError> {
    let output = crate::engine::host_cli::checked_output(
        listing_command(cli.clone()).args([
            "ps",
            "-a",
            "--no-trunc",
            "--format",
            "{{.ID}}\t{{.Names}}",
        ]),
        cli.bin,
        timeout,
    )?;
    Ok(String::from_utf8_lossy(&output.stdout)
        .lines()
        .any(|row| row.split('\t').any(|field| field == id)))
}

/// Docker label applied to every awman-spawned container so `list_running`
/// can filter to ours. Lives on `ContainerCli` so the shared process module
/// and this backend cannot drift apart.
const AWMAN_LABEL: &str = ContainerCli::DOCKER.label;

#[derive(Debug, Default)]
pub(super) struct DockerBackend {
    env: Option<crate::data::config::env::EnvSnapshot>,
}

impl DockerBackend {
    pub(super) fn new(env: crate::data::config::env::EnvSnapshot) -> Self {
        Self { env: Some(env) }
    }
    fn cli(&self) -> ContainerCli {
        let cli = ContainerCli::DOCKER;
        match &self.env {
            Some(env) => cli.in_env(env.clone()),
            None => cli,
        }
    }
}

impl ContainerBackend for DockerBackend {
    super::host_cli_backend::host_cli_build_backend_ops!();
    fn inspect(
        &self,
        handle: &AgentHandle,
    ) -> Result<crate::engine::agent_runtime::execution::AgentDetail, EngineError> {
        super::backend::inspect_from_listing(self, handle)
    }
    fn project_resources_present(
        &self,
        project_id: crate::data::project::ProjectId,
    ) -> Result<bool, EngineError> {
        let project = format!("label=awman.project={project_id}");
        let cli = self.cli();
        let output = crate::engine::host_cli::checked_output(
            cli.command()
                .args([
                    "ps",
                    "-a",
                    "--no-trunc",
                    "--filter",
                    &project,
                    "--format",
                    "{{.ID}}",
                ])
                .stdout(Stdio::piped())
                .stderr(Stdio::null()),
            cli.bin,
            crate::engine::host_cli::CLI_TIMEOUT,
        )?;
        if !output.status.success() {
            return Err(EngineError::Container(
                "project runtime inspection failed".into(),
            ));
        }
        Ok(!String::from_utf8_lossy(&output.stdout).trim().is_empty())
    }
    fn host_access_address(&self) -> Result<Option<std::net::IpAddr>, EngineError> {
        super::docker_host_access::bridge_address(&self.cli())
    }
    /// The daemon ID (`docker info`): stable for one daemon, different for
    /// another context, `DOCKER_HOST` or a rootless socket.
    fn launch_cli(&self) -> Option<std::path::PathBuf> {
        Some(self.cli().program())
    }
    fn project_runtime_endpoint(&self) -> Result<String, EngineError> {
        let cli = self.cli();
        let output = crate::engine::host_cli::checked_output(
            cli.command()
                .args(["info", "--format", "{{.ID}}"])
                .stdout(Stdio::piped())
                .stderr(Stdio::null()),
            cli.bin,
            crate::engine::host_cli::CLI_TIMEOUT,
        )?;
        let id = String::from_utf8_lossy(&output.stdout).trim().to_string();
        if !output.status.success()
            || id.is_empty()
            || id.len() > 256
            || !id
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, ':' | '-' | '_' | '.'))
        {
            return Err(EngineError::Container(
                "the Docker daemon identity could not be read".into(),
            ));
        }
        Ok(format!("docker:{id}"))
    }
    fn inspect_image(
        &self,
        tag: &str,
    ) -> Result<Option<super::runtime::ImageMetadata>, EngineError> {
        super::image_metadata::inspect(self.cli(), tag)
    }
    fn list_images_by_repo(
        &self,
        repo: &crate::data::image_inputs::RepoKey,
    ) -> Result<Vec<super::runtime::ImageMetadata>, EngineError> {
        super::image_metadata::list_by_repo(self.cli(), repo)
    }

    fn build(
        &self,
        mut options: ResolvedContainerOptions,
    ) -> Result<Box<dyn AgentInstance>, EngineError> {
        // The host environment first: it names the runtime endpoint
        // (`DOCKER_HOST`) the read-only check must protect.
        if options.host_env.is_none() {
            options.host_env = self.env.clone();
        }
        options.validate_read_only_workspace()?;
        options.require_protected_git_view(self.protected_git_view(), self.name())?;
        self.capabilities()
            .require_workspace_exclusions(&options.workspace_exclusions, self.name())?;
        let cli = options
            .host_env
            .as_ref()
            .map(|env| self.cli().in_env(env.clone()))
            .unwrap_or_else(|| self.cli());
        let image = options
            .image
            .clone()
            .ok_or_else(|| EngineError::MissingRequiredOption("Image".into()))?;
        let name = options.name.clone().unwrap_or_else(|| {
            ContainerName::new(crate::engine::container::naming::generate_container_name())
        });
        // Refuse a launch whose agent argv cannot be built (a tool list the
        // agent has no flag for) before any lease or child exists.
        AgentArgv::from_options(&options)?;
        // Register a refresh lease for every file-delivered credential BEFORE
        // the container is built and its child spawned — the single choke point
        // (INV-6). No-op for every launch that carries no such credential.
        let leases = register_container_leases(&options, &name.0);
        // Docker's CLI has a native `attach` verb, so no attach-rendezvous
        // hook is needed (`ContainerBackend::attach` below opens
        // `docker attach`). Apple, which has no such verb, passes one.
        Ok(Box::new(ContainerInstance::new(
            cli, image, name, options, leases, None,
        )))
    }

    fn list_running(&self, _session: &Session) -> Result<Vec<AgentHandle>, EngineError> {
        list_owned_containers(self.cli(), false)
    }

    fn list_running_all(&self) -> Result<Vec<AgentHandle>, EngineError> {
        list_owned_containers(self.cli(), false)
    }

    fn list_stopped(&self) -> Result<Vec<AgentHandle>, EngineError> {
        // Keep the ownership label and the legacy name-prefix route in sync.
        list_owned_containers(self.cli(), true)
    }

    fn list_dangling_images(
        &self,
    ) -> Result<Vec<crate::engine::container::runtime::ContainerImageInfo>, EngineError> {
        use crate::engine::container::runtime::ContainerImageInfo;
        let format = "{{.ID}}\t{{.Repository}}:{{.Tag}}\t{{.Size}}";
        let output = self
            .cli()
            .command()
            .args([
                "images",
                "--filter",
                "label=awman=true",
                "--filter",
                "dangling=true",
                "--format",
                format,
            ])
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .output();
        let output = match output {
            Ok(o) if o.status.success() => o,
            // Docker missing or query failed: return an empty list. Callers use
            // `is_available()` to decide whether Docker is reachable at all.
            _ => return Ok(Vec::new()),
        };
        let stdout = String::from_utf8_lossy(&output.stdout);
        let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();
        let mut images: Vec<ContainerImageInfo> = Vec::new();
        for line in stdout.lines() {
            let parts: Vec<&str> = line.splitn(3, '\t').collect();
            if parts.len() < 3 {
                continue;
            }
            let id = parts[0].to_string();
            if id.is_empty() {
                continue;
            }
            if !seen.insert(id.clone()) {
                continue;
            }
            images.push(ContainerImageInfo {
                id,
                repo_tag: parts[1].to_string(),
                size: parts[2].to_string(),
            });
        }
        Ok(images)
    }

    fn stats(&self, handle: &AgentHandle) -> Result<AgentStats, EngineError> {
        let output = crate::engine::host_cli::checked_output(
            self.cli()
                .command()
                .args([
                    "stats",
                    "--no-stream",
                    "--format",
                    "{{.Name}}|{{.CPUPerc}}|{{.MemUsage}}",
                    &handle.id,
                ])
                .stdout(Stdio::piped())
                .stderr(Stdio::null()),
            "docker",
            crate::engine::host_cli::CLI_TIMEOUT,
        )?;
        if !output.status.success() {
            return Err(EngineError::Container(format!(
                "docker stats failed for container {}",
                handle.name
            )));
        }
        let line = String::from_utf8_lossy(&output.stdout).trim().to_string();
        parse_stats_line(&line, &handle.name)
    }

    fn attach(&self, handle: &AgentHandle) -> Result<Box<dyn AgentInstance>, EngineError> {
        verify_attach_git_protection(self.cli(), handle)?;
        let redaction = attach_output_redaction(self.cli(), &handle.id)?;
        Ok(
            crate::engine::agent_runtime::execution::with_output_redaction(
                Box::new(AttachInstance {
                    cli: self.cli(),
                    handle: handle.clone(),
                }),
                redaction,
            ),
        )
    }

    fn list_running_with_name_prefix(&self, prefix: &str) -> Result<Vec<AgentHandle>, EngineError> {
        query_agent_listing(
            self.cli(),
            &[
                "ps",
                "--no-trunc",
                "--filter",
                &format!("name={prefix}"),
                "--format",
                AGENT_LIST_FORMAT,
            ],
        )
    }

    fn list_all_with_name_prefix(&self, prefix: &str) -> Result<Vec<AgentHandle>, EngineError> {
        let mut handles = list_all_filtered(self.cli(), &format!("name={prefix}"))?;
        // Docker's name filter matches anywhere in the name.
        handles.retain(|handle| handle.name.starts_with(prefix));
        Ok(handles)
    }

    fn list_all_with_label(&self, key: &str, value: &str) -> Result<Vec<AgentHandle>, EngineError> {
        list_all_filtered(self.cli(), &format!("label={key}={value}"))
    }

    fn kind(&self) -> crate::data::config::runtime::RuntimeKind {
        crate::data::config::runtime::RuntimeKind::Docker
    }

    fn name(&self) -> &'static str {
        "docker"
    }

    fn display_name(&self) -> &'static str {
        "Docker"
    }

    fn capabilities(&self) -> &'static Capabilities {
        &CONTAINER_CAPABILITIES
    }

    fn protected_git_view(&self) -> bool {
        true
    }

    fn reattach_after_owner_exit(&self) -> bool {
        true
    }

    fn is_available(&self) -> Result<(), EngineError> {
        host_cli_backend::cli_is_available(self.cli(), &["info", "--format", "{{.ServerVersion}}"])
    }

    fn resource_label(
        &self,
        handle: &AgentHandle,
        key: &str,
    ) -> Result<Option<String>, EngineError> {
        let format = format!("{{{{index .Config.Labels \"{key}\"}}}}");
        let out = host_cli_backend::cli_inspect(&self.cli(), &["--format", &format], &handle.id)?;
        let value = String::from_utf8_lossy(&out.stdout).trim().to_owned();
        Ok((!value.is_empty() && value != "<no value>").then_some(value))
    }
    fn stop(
        &self,
        handle: &AgentHandle,
        request: &StopRequest,
    ) -> Result<StopOutcome, EngineError> {
        host_cli_backend::cli_stop_and_remove(&self.cli(), &handle.id, request)
    }

    fn remove_agent_checked(
        &self,
        handle: &AgentHandle,
        execution: &str,
    ) -> Result<(), EngineError> {
        // Docker's full content-independent container ID cannot resolve a name replacement.
        if handle.id.len() != 64 || !handle.id.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(EngineError::Container(
                "identity-checked removal requires a full container ID".into(),
            ));
        }
        if self
            .resource_label(handle, "awman.profile-execution")?
            .as_deref()
            != Some(execution)
        {
            return Err(EngineError::Container(
                "container execution owner changed".into(),
            ));
        }
        self.remove_agent(&handle.id)
    }

    fn remove_agent(&self, id: &str) -> Result<(), EngineError> {
        host_cli_backend::cli_remove(self.cli(), "rm", id)
    }

    fn image_exists(&self, tag: &str) -> Result<bool, EngineError> {
        host_cli_backend::cli_image_exists(self.cli(), tag)
    }

    fn run_probe(
        &self,
        request: &crate::engine::container::backend::ProbeRequest<'_>,
    ) -> Result<String, EngineError> {
        host_cli_backend::cli_run_probe(self.cli(), request)
    }

    fn image_id(&self, tag: &str) -> Result<Option<String>, EngineError> {
        host_cli_backend::cli_image_id(self.cli(), tag)
    }

    fn build_image(
        &self,
        request: &crate::engine::container::BuildRequest,
        on_line: &mut dyn FnMut(&str),
    ) -> Result<(), EngineError> {
        request.require_runtime_build()?;
        // The build runs with BuildKit forced on, so a CLI without it
        // refuses rather than falling back to the classic builder; say why.
        match host_cli_backend::cli_build_image(self.cli(), request, on_line) {
            Err(EngineError::ImageBuildExitNonzero { .. })
                if host_cli_backend::cli_buildx_available(&self.cli(), request.cancel.clone())
                    == Some(false) =>
            {
                Err(EngineError::ImageBuilder(
                    crate::engine::error::BuilderFailure::BuildKitUnavailable {
                        builder: "Docker".into(),
                    },
                ))
            }
            other => other,
        }
    }

    fn import_image(
        &self,
        _request: &ImageImportRequest,
        _sink: &mut dyn UserMessageSink,
    ) -> Result<ImportedImage, EngineError> {
        Err(EngineError::UnsupportedOnRuntime {
            runtime: self.name(),
            operation: "image import",
        })
    }

    fn remove_image(&self, id: &str) -> Result<(), EngineError> {
        host_cli_backend::cli_remove(self.cli(), "rmi", id)
    }

    /// Docker and Apple Containers have no builtin launch settings; the
    /// request's `builtin_launch` is ignored.
    fn start_project_background(
        &self,
        mut options: ResolvedContainerOptions,
        _request: &crate::engine::container::background::BackgroundLaunchRequest<'_>,
    ) -> Result<String, EngineError> {
        if options.host_env.is_none() {
            options.host_env = self.env.clone();
        }
        options.require_protected_git_view(self.protected_git_view(), self.name())?;
        self.capabilities()
            .require_workspace_exclusions(&options.workspace_exclusions, self.name())?;
        background::default_start_project_background(self.cli(), options)
    }

    fn exec_in_background(
        &self,
        id: &str,
        command: &str,
        working_dir: &str,
        env: Option<&HashMap<String, String>>,
    ) -> Result<ExecOutput, EngineError> {
        background::default_exec_in_background(self.cli(), id, command, working_dir, env)
    }

    fn exec_in_background_streaming(
        &self,
        request: &crate::engine::container::background::BackgroundExecRequest<'_>,
        on_line: &mut dyn FnMut(&str),
    ) -> Result<ExecOutput, EngineError> {
        background::default_exec_in_background_streaming(self.cli(), request, on_line)
    }

    fn stop_and_remove(&self, id: &str) -> Result<(), EngineError> {
        host_cli_backend::cli_stop_and_remove(&self.cli(), id, &StopRequest::graceful())?
            .into_result()
    }

    fn image_home_dir(&self, tag: &str) -> Result<Option<String>, EngineError> {
        docker_image_home_dir(self.cli(), tag)
    }
}

/// The image config line that carries its user, after its env lines.
const IMAGE_USER_MARKER: &str = "awman-image-user:";

/// `tag`'s effective home from `docker image inspect`
/// ([`super::backend::effective_image_home`]). `None` when the image is
/// missing; a CLI that cannot be run or fails is an error.
fn docker_image_home_dir(cli: ContainerCli, tag: &str) -> Result<Option<String>, EngineError> {
    // One env entry per line, then the user on a marked line, so neither
    // needs JSON parsing. An unset User prints an empty marker line.
    let format = format!(
        "{{{{range .Config.Env}}}}{{{{println .}}}}{{{{end}}}}{IMAGE_USER_MARKER}{{{{.Config.User}}}}"
    );
    let Some(stdout) = super::image_metadata::inspect_stdout(
        cli,
        &["image", "inspect", "--format", &format, tag],
    )?
    else {
        return Ok(None);
    };
    let stdout = String::from_utf8_lossy(&stdout);
    let mut home = None;
    let mut user = None;
    for line in stdout.lines() {
        if let Some(rest) = line.strip_prefix(IMAGE_USER_MARKER) {
            user = Some(rest.trim().to_string());
        } else if let Some(rest) = line.strip_prefix("HOME=") {
            home = Some(rest.trim().to_string());
        }
    }
    super::backend::effective_image_home(tag, home.as_deref(), user.as_deref()).map(Some)
}

// ─── Attach (re-attach into a foreign, already-running container) ───────────

/// `BridgeConfig` for an attach session. Identical to `bridge_config_for`
/// except `cancel_on_grace_expired` is `None`: the grace-expiry cancel issues
/// `docker stop <name>`, which would be wrong for a container this process
/// does not own. An attach session's own exit is authoritative.
pub(super) fn attach_bridge_config(
    grace_timeout: std::time::Duration,
    stuck_timeout: std::time::Duration,
) -> crate::engine::container::io_bridge::BridgeConfig {
    crate::engine::container::io_bridge::BridgeConfig {
        output_redaction: Default::default(),
        startup_timing: Default::default(),
        grace_timeout,
        stuck_timeout,
        container_start_delay: std::time::Duration::ZERO,
        cancel_on_grace_expired: None,
        output_tail: std::sync::Arc::new(
            crate::engine::agent_runtime::output_tail::OutputTail::with_default_capacity(),
        ),
        output_broadcast: None,
        acp_gates: None,
        terminal: None,
        program_status: Default::default(),
    }
}

/// Kill only the local runtime attach client process. Never
/// touches the target container — attach must never stop a container another
/// process owns.
pub(super) fn kill_local_exec(pid: Option<u32>) {
    if let Some(pid) = pid {
        #[cfg(unix)]
        {
            let _ = nix::sys::signal::kill(
                nix::unistd::Pid::from_raw(pid as i32),
                nix::sys::signal::Signal::SIGKILL,
            );
        }
        #[cfg(not(unix))]
        {
            let _ = pid; // best-effort no-op; the container is never touched
        }
    }
}

/// Refuse old containers and changed host layouts before reconnecting to
/// their input. Inspection re-derives the identity; it never repairs Git.
fn verify_attach_git_protection(
    cli: ContainerCli,
    handle: &AgentHandle,
) -> Result<(), EngineError> {
    let output = crate::engine::host_cli::checked_output(
        cli.command()
            .args(["inspect", "--format", "{{json .}}", &handle.id]),
        cli.bin,
        crate::engine::host_cli::CLI_TIMEOUT,
    )?;
    let value: serde_json::Value =
        serde_json::from_slice(&output.stdout).map_err(|_| EngineError::GitProtectionMismatch {
            subject: handle.name.clone(),
            checkout: "/workspace".into(),
        })?;
    validate_attach_git_protection(&value, &handle.name, &cli.snapshot())?;
    super::exclusion_mounts::validate_attach(&value, &handle.name)
}

/// Validate Docker inspection data through the same Git plan and final-union
/// validator used for create. Public for component evidence; no Docker needed.
pub fn validate_attach_git_protection(
    value: &serde_json::Value,
    subject: &str,
    env: &crate::data::config::env::EnvSnapshot,
) -> Result<(), EngineError> {
    use crate::data::git_layout::{git_protection_identity, GIT_PROTECTION_LABEL};
    use crate::data::workspace::WorkspaceAccess;
    let mounts = value["Mounts"]
        .as_array()
        .ok_or_else(|| EngineError::GitProtectionMismatch {
            subject: subject.into(),
            checkout: "/workspace".into(),
        })?;
    let mut plans = Vec::new();
    let mut unmounted = Vec::new();
    let mut union = Vec::new();
    let mut checkout = PathBuf::from("/workspace");
    for mount in mounts {
        if mount["Type"] != "bind" {
            continue;
        }
        let source = mount["Source"]
            .as_str()
            .ok_or_else(|| EngineError::Config("missing Docker bind source".into()))?;
        let guest = mount["Destination"]
            .as_str()
            .ok_or_else(|| EngineError::Config("missing Docker bind destination".into()))?;
        let access = WorkspaceAccess::from_read_only(mount["RW"] != true);
        union.push(OverlaySpec {
            host_path: source.into(),
            container_path: guest.into(),
            permission: if access.is_read_only() {
                OverlayPermission::ReadOnly
            } else {
                OverlayPermission::ReadWrite
            },
        });
        if guest == "/workspace"
            || (Path::new(guest).parent() == Some(Path::new("/workspace/repos")))
        {
            checkout = source.into();
            // Inspect, do not create the registry while reattaching.
            let git = crate::engine::git::GitEngine::with_env(env.clone());
            if let Some(layout) = git.protected_layout(Path::new(source), Path::new(source))? {
                let present = crate::data::git_layout::PresentOptionalPaths::observe(&layout);
                plans.push(layout.plan(Path::new(guest), access, &present)?);
            } else {
                let authority = crate::data::mount_authority::MountAuthority::local_invocation(
                    Path::new(source),
                );
                unmounted.push((PathBuf::from(source), authority.unmounted_git_roots()));
            }
        }
    }
    let mismatch = || EngineError::GitProtectionMismatch {
        subject: subject.into(),
        checkout: checkout.clone(),
    };
    if plans.len() > 1 {
        let order: Vec<String> = value["Config"]["Labels"]["awman.git-protection-order"]
            .as_str()
            .and_then(|s| serde_json::from_str(s).ok())
            .ok_or_else(mismatch)?;
        if order.len() != plans.len()
            || plans.iter().any(|p| {
                order
                    .iter()
                    .filter(|guest| Path::new(guest) == p.workspace_guest())
                    .count()
                    != 1
            })
        {
            return Err(mismatch());
        }
        plans.sort_by_key(|p| {
            order
                .iter()
                .position(|guest| Path::new(guest) == p.workspace_guest())
        });
    }
    super::options::protected_git::validate_unmounted_aliases(&unmounted, &union)
        .map_err(|_| mismatch())?;
    let label = value["Config"]["Labels"][GIT_PROTECTION_LABEL].as_str();
    if label != Some(git_protection_identity(&plans).as_str()) {
        return Err(mismatch());
    }
    super::options::protected_git::validate_union(&plans.iter().collect::<Vec<_>>(), &union, &[])
        .map_err(|_| mismatch())?;
    Ok(())
}

fn attach_output_redaction(
    cli: ContainerCli,
    id: &str,
) -> Result<crate::engine::auth::redaction::RedactionSet, EngineError> {
    let set = crate::engine::auth::redaction::RedactionSet::new();
    let label = |name: &str| -> Result<String, EngineError> {
        let format = format!("{{{{index .Config.Labels \"{name}\"}}}}");
        let output = crate::engine::host_cli::checked_output(
            cli.command().args(["inspect", "--format", &format, id]),
            cli.bin,
            crate::engine::host_cli::CLI_TIMEOUT,
        )?;
        if !output.status.success() {
            return Err(EngineError::Container(
                "cannot inspect output protection for attach".into(),
            ));
        }
        let value = String::from_utf8_lossy(&output.stdout).trim().to_owned();
        // Older containers have no such label.
        Ok(if value == "<no value>" {
            String::new()
        } else {
            value
        })
    };
    // The launch's login files, with the values they hold now.
    let files = label(super::options::OUTPUT_SECRET_FILES_LABEL)?;
    if !files.is_empty() {
        let paths: Vec<PathBuf> = serde_json::from_str(&files).map_err(|_| {
            EngineError::Container("invalid output protection metadata for attach".into())
        })?;
        for path in &paths {
            for value in crate::engine::auth::redaction::login_values_at(path) {
                set.add(value);
            }
        }
    }
    let names = label(super::options::OUTPUT_SECRET_ENV_LABEL)?;
    if names.is_empty() {
        return Ok(set);
    }
    if !names.split(',').all(is_env_var_name) {
        return Err(EngineError::Container(
            "invalid output protection metadata for attach".into(),
        ));
    }
    let output = crate::engine::host_cli::checked_output(
        cli.command()
            .args(["inspect", "--format", "{{json .Config.Env}}", id]),
        cli.bin,
        crate::engine::host_cli::CLI_TIMEOUT,
    )?;
    if !output.status.success() {
        return Err(EngineError::Container(
            "cannot recover output protection for attach".into(),
        ));
    }
    let env: Vec<String> = serde_json::from_slice(&output.stdout)
        .map_err(|_| EngineError::Container("cannot decode output protection for attach".into()))?;
    for name in names.split(',') {
        let value = env
            .iter()
            .filter_map(|entry| entry.split_once('='))
            .find(|(key, _)| *key == name)
            .map(|(_, value)| value)
            .ok_or_else(|| {
                EngineError::Container("missing output protection value for attach".into())
            })?;
        set.add(crate::engine::auth::credential::SecretString::new(value));
    }
    Ok(set)
}

/// Configured-but-not-running attach handle. `run_with_frontend` opens a
/// `docker attach` session to PID 1's existing terminal and bridges it through
/// the same PTY/piped machinery a fresh `docker run` uses.
struct AttachInstance {
    cli: ContainerCli,
    handle: AgentHandle,
}

impl AgentInstance for AttachInstance {
    fn handle_preview(&self) -> AgentHandlePreview {
        AgentHandlePreview {
            id: self.handle.id.clone(),
            name: self.handle.name.clone(),
            image: self.handle.image_tag.clone(),
        }
    }

    fn run_with_frontend(
        self: Box<Self>,
        mut frontend: Box<dyn crate::engine::agent_runtime::frontend::AgentFrontend>,
    ) -> Result<AgentExecution, EngineError> {
        let started_at = chrono::Utc::now();
        let handle = self.handle.clone();

        frontend.report_status(
            crate::engine::agent_runtime::frontend::AgentStatus::Running {
                container_name: handle.name.clone(),
            },
        );

        let startup_timing = frontend.startup_timing();
        let grace_timeout = frontend.grace_timeout();
        let stuck_timeout = frontend.stuck_timeout();
        let io = frontend.take_io();
        let mut bridge_cfg = attach_bridge_config(grace_timeout, stuck_timeout);
        bridge_cfg.startup_timing = startup_timing;
        bridge_cfg.program_status = frontend.program_status_config();
        bridge_cfg.output_redaction = frontend.output_redaction();

        // `docker attach` reconnects to the container's primary process (the
        // agent launched by `docker run -it`), rather than creating a sibling
        // shell with `docker exec`. The outer bridge PTY carries terminal size
        // and resize signals to the attach client.
        //
        // No `--sig-proxy=false`: every awman agent container has a TTY, where
        // signal proxying is inapplicable — and newer Docker CLIs reject the
        // flag outright for TTY containers, which made the attach client exit
        // immediately and the TUI attach session collapse on arrival. Session
        // teardown never relied on it either (`kill_local_exec` SIGKILLs the
        // local client, and SIGKILL is never proxied).
        let argv = vec!["attach".to_string(), handle.id.clone()];
        if io.initial_size.is_some() {
            return spawn_pty_bridged_attach(
                self.cli.clone(),
                io,
                argv,
                started_at,
                handle,
                bridge_cfg,
            );
        }

        spawn_piped_attach(self.cli.clone(), io, argv, started_at, handle, bridge_cfg)
    }
}

/// Spawn `docker attach` via `portable-pty` and bridge the PTY master to the
/// frontend's `AgentIo`. Mirrors `spawn_pty_bridged_docker` but substitutes
/// the exec argv and produces an `AttachExecution`.
fn spawn_pty_bridged_attach(
    cli: ContainerCli,
    io: crate::engine::agent_runtime::frontend::AgentIo,
    argv: Vec<String>,
    started_at: chrono::DateTime<chrono::Utc>,
    handle: crate::data::session::AgentHandle,
    bridge_cfg: crate::engine::container::io_bridge::BridgeConfig,
) -> Result<AgentExecution, EngineError> {
    use portable_pty::{native_pty_system, PtySize};

    let (cols, rows) = io.initial_size.expect("PTY path requires initial_size");
    let pty_system = native_pty_system();
    let pair = pty_system
        .openpty(PtySize {
            rows,
            cols,
            pixel_width: 0,
            pixel_height: 0,
        })
        .map_err(|e| EngineError::Container(format!("openpty: {e}")))?;

    let snapshot = cli.snapshot();
    let mut cmd = crate::engine::host_cli::pty_command(&snapshot, "docker");
    for arg in &argv {
        cmd.arg(arg);
    }

    let child = pair
        .slave
        .spawn_command(cmd)
        .map_err(|e| EngineError::Container(format!("spawn docker attach via pty: {e}")))?;
    let child_pid = child.process_id();

    let (master_arc, bridge) =
        crate::engine::container::io_bridge::bridge_pty(io, pair, bridge_cfg)?;

    let backend = AttachExecution {
        child: None,
        pty_child: Some(child),
        pty_master: Some(master_arc),
        stdin_injector: Some(bridge.stdin_injector),
        child_pid,
        started_at,
        output_tail: bridge.output_tail.clone(),
    };
    Ok(AgentExecution::new(
        handle,
        Box::new(backend),
        bridge.stuck_tx,
        Some(bridge.output_tail),
    )
    .with_program_status(bridge.program_status))
}

/// Spawn `docker attach` with piped stdio and bridge through `AgentIo`. Mirrors
/// `spawn_piped_docker` but substitutes the exec argv and produces an
/// `AttachExecution`.
fn spawn_piped_attach(
    cli: ContainerCli,
    io: crate::engine::agent_runtime::frontend::AgentIo,
    argv: Vec<String>,
    started_at: chrono::DateTime<chrono::Utc>,
    handle: crate::data::session::AgentHandle,
    bridge_cfg: crate::engine::container::io_bridge::BridgeConfig,
) -> Result<AgentExecution, EngineError> {
    let mut cmd = cli.command();
    cmd.args(&argv);
    cmd.stdin(Stdio::piped());
    cmd.stdout(Stdio::piped());
    cmd.stderr(Stdio::piped());

    let mut child = cmd.spawn().map_err(|e| {
        if e.kind() == std::io::ErrorKind::NotFound {
            EngineError::ContainerRuntimeUnavailable {
                binary: "docker".into(),
            }
        } else {
            EngineError::Container(format!("spawn docker attach: {e}"))
        }
    })?;
    let child_pid = Some(child.id());

    let bridge = crate::engine::container::io_bridge::bridge_piped(io, &mut child, bridge_cfg);
    // Headless attach: close the child's stdin after the bridge wires up
    // so a shell that reads to EOF exits cleanly (matches the run piped path).
    drop(bridge.stdin_injector);

    let backend = AttachExecution {
        child: Some(child),
        pty_child: None,
        pty_master: None,
        stdin_injector: None,
        child_pid,
        started_at,
        output_tail: bridge.output_tail.clone(),
    };
    Ok(AgentExecution::new(
        handle,
        Box::new(backend),
        bridge.stuck_tx,
        Some(bridge.output_tail),
    )
    .with_program_status(bridge.program_status))
}

/// Execution backend for an attach session. Identical to `DockerExecution`
/// except cancellation kills only the local `docker attach` client — never
/// `docker stop <name>`, because the target container belongs to another
/// process.
struct AttachExecution {
    child: Option<std::process::Child>,
    pty_child: Option<Box<dyn portable_pty::Child + Send + Sync>>,
    pty_master: Option<std::sync::Arc<std::sync::Mutex<Box<dyn portable_pty::MasterPty + Send>>>>,
    stdin_injector: Option<tokio::sync::mpsc::UnboundedSender<Vec<u8>>>,
    /// PID of the local `docker attach` client, captured at spawn.
    child_pid: Option<u32>,
    started_at: chrono::DateTime<chrono::Utc>,
    output_tail: std::sync::Arc<crate::engine::agent_runtime::OutputTail>,
}

impl AttachExecution {
    fn check_establishment(&self, exit_code: i32) -> Result<(), EngineError> {
        if exit_code != 0 {
            self.output_tail
                .wait_for_writers(std::time::Duration::from_secs(1));
            let output = self.output_tail.snapshot_text();
            if output.lines().any(|line| {
                let line = line.to_ascii_lowercase();
                line.contains("error response from daemon:")
                    || line.contains("no such container")
                    || line.starts_with("cannot connect to the docker daemon")
            }) {
                return Err(EngineError::Container(format!(
                    "docker attach failed: {}",
                    output.trim()
                )));
            }
        }
        Ok(())
    }
}

impl ExecutionBackend for AttachExecution {
    fn wait_blocking(mut self: Box<Self>) -> Result<AgentExitInfo, EngineError> {
        if let Some(mut child) = self.pty_child.take() {
            let status = child
                .wait()
                .map_err(|e| EngineError::Container(format!("wait docker attach (pty): {e}")))?;
            self.pty_master = None;
            let exit_code = status.exit_code().try_into().unwrap_or(-1);
            self.check_establishment(exit_code)?;
            return Ok(AgentExitInfo {
                exit_code,
                signal: None,
                started_at: self.started_at,
                ended_at: chrono::Utc::now(),
            });
        }

        let mut child = self
            .child
            .take()
            .ok_or_else(|| EngineError::Container("execution already waited".into()))?;
        let status = child
            .wait()
            .map_err(|e| EngineError::Container(format!("wait docker attach: {e}")))?;

        clear_stdio_nonblocking();

        let exit_code = status.code().unwrap_or(-1);
        self.check_establishment(exit_code)?;
        #[cfg(unix)]
        let signal = {
            use std::os::unix::process::ExitStatusExt;
            status.signal()
        };
        #[cfg(not(unix))]
        let signal = None;

        Ok(AgentExitInfo {
            exit_code,
            signal,
            started_at: self.started_at,
            ended_at: chrono::Utc::now(),
        })
    }

    fn try_inject_stdin(&self, bytes: &[u8]) -> Result<bool, EngineError> {
        if let Some(tx) = &self.stdin_injector {
            tx.send(bytes.to_vec())
                .map_err(|e| EngineError::Container(format!("inject stdin: {e}")))?;
            return Ok(true);
        }
        Ok(false)
    }

    fn cancel(&self) -> Result<(), EngineError> {
        kill_local_exec(self.child_pid);
        Ok(())
    }

    fn cancel_handle(&self) -> crate::engine::agent_runtime::execution::CancelHandle {
        let pid = self.child_pid;
        crate::engine::agent_runtime::execution::CancelHandle::new(move || {
            kill_local_exec(pid);
            Ok(())
        })
    }
}

/// The declared `env()` passthrough names that actually resolve on this host,
/// paired with their values.
///
/// This is the one place the passthrough gate is decided, so `build_run_argv`
/// (which emits the name-only `-e NAME`) and the spawn paths in `process.rs`
/// (which set the value on the child's environment) can never disagree about
/// which names are being passed through.
///
/// Resolution goes through [`host_var`](crate::data::config::env::host_var), so
/// a squad daemon sees values pushed into its in-memory overlay as well as its
/// own process environment. A name that resolves to `Some("")` is still
/// included: that is bit-for-bit today's `std::env::var(..).is_ok()` gate, and
/// changing it would silently alter CLI/TUI behaviour for a variable that is
/// deliberately set to the empty string.
fn resolve_env_passthrough_raw(options: &ResolvedContainerOptions) -> Vec<(String, String)> {
    let mut values: Vec<_> = if let Some(grants) = &options.resolved_env_grants {
        grants
            .iter()
            .filter(|(key, _)| is_env_var_name(key))
            .map(|(key, value)| (key.clone(), value.expose().to_string()))
            .collect()
    } else {
        options
            .env_passthrough
            .iter()
            .filter(|envvar| is_env_var_name(&envvar.0))
            .filter_map(|envvar| {
                options
                    .host_env
                    .as_ref()
                    .map_or_else(
                        || crate::data::config::env::host_var(&envvar.0),
                        |env| env.host_payload(&envvar.0),
                    )
                    .map(|value| (envvar.0.clone(), value))
            })
            .collect()
    };
    for (key, value) in &options.env_overrides {
        if crate::data::config::workflows::valid_env_name(key) {
            values.retain(|(name, _)| name != key);
            values.push((key.clone(), value.expose().to_string()));
        }
    }
    values
}

/// [`resolve_env_passthrough_raw`] minus host-terminal variables (WI 0141 §3).
///
/// `TERM` and `COLORTERM` are also removed here: the container gets them from
/// [`terminal_env_literals`], never from the host.
pub(super) fn resolve_env_passthrough(options: &ResolvedContainerOptions) -> Vec<(String, String)> {
    resolve_env_passthrough_raw(options)
        .into_iter()
        .filter(|(name, _)| !is_screened_run_var(name))
        .collect()
}

/// A name the run must never set from the host or an option source: a
/// host-terminal variable, or `TERM`/`COLORTERM`, which only the normalised
/// [`scrubbed_env_literals`] may set (WI 0141 §3).
fn is_screened_run_var(name: &str) -> bool {
    is_host_terminal_var(name) || name == "TERM" || name == "COLORTERM"
}

/// The agent credentials minus screened names. Credential env vars come from
/// agent definitions and run options, so they pass the same deny-list as
/// every other source; ordinary credential names are unaffected. Used by the
/// argv builder and by every spawn path that sets their values.
pub(super) fn screened_agent_credentials(
    options: &ResolvedContainerOptions,
) -> Vec<(String, String)> {
    options
        .agent_credentials
        .iter()
        .filter(|(name, _)| !is_screened_run_var(name))
        .cloned()
        .collect()
}

/// The `KEY=VALUE` literals for a run: the options' `env_literal`s plus the
/// terminal variables, scrubbed by the one deny-list call for this backend.
pub(super) fn scrubbed_env_literals(options: &ResolvedContainerOptions) -> Vec<(String, String)> {
    let literals = options
        .env_literal
        .iter()
        .map(|l| (l.key.clone(), l.value.clone()))
        .collect();
    scrub_run_env(
        literals,
        options
            .host_env
            .as_ref()
            .map_or_else(
                || crate::data::config::env::host_var("COLORTERM"),
                |env| env.get("COLORTERM").map(str::to_owned),
            )
            .as_deref(),
    )
    .kept
}

/// The user-facing notice for host-terminal variables an overlay or the agent
/// asked for that were not passed, or `None`. The run path writes it to the
/// frontend; [`build_run_argv`] also logs it.
pub fn host_terminal_env_notice(options: &ResolvedContainerOptions) -> Option<String> {
    let mut requested = resolve_env_passthrough_raw(options);
    requested.extend(
        options
            .env_literal
            .iter()
            .map(|l| (l.key.clone(), l.value.clone())),
    );
    requested.extend(options.agent_credentials.iter().cloned());
    if let Some((env_var, _, container_path)) = &options.system_prompt_env_file {
        requested.push((env_var.clone(), container_path.display().to_string()));
    }
    scrub_run_env(requested, None).notice()
}

/// Whether a passthrough name is a usable environment variable name.
///
/// `env()` validates this at the front door, but a task created before that
/// validation existed still carries whatever it was given, and these names now
/// reach `Command::env` on the spawn paths: a `=` there produces a malformed
/// environment entry rather than a passthrough, and a NUL fails the spawn
/// outright. Such a name could never have worked, so dropping it is not a
/// behaviour change anyone can depend on.
fn is_env_var_name(name: &str) -> bool {
    name.starts_with(|c: char| c.is_ascii_alphabetic() || c == '_')
        && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
}

/// Translate `ResolvedContainerOptions` into a `docker run` argv (without the
/// leading `docker` binary).
pub(super) fn build_run_argv(
    name: &ContainerName,
    image: &ImageRef,
    options: &ResolvedContainerOptions,
) -> Result<Vec<String>, EngineError> {
    options.validate_read_only_workspace()?;
    let mut args: Vec<String> = vec!["run".into()];
    if options.remove_on_exit {
        args.push("--rm".into());
    }
    if options.acp {
        // ACP launch: piped stdio, never a PTY — even for an interactive run.
        // A newline-delimited JSON-RPC 2.0 channel must never pass through a
        // PTY's cooked-mode / echo / ANSI layer, so we allocate `-i` (stdin
        // attached, no `-t`). This adds NO new host exposure — no ports, no
        // `--network`, no new mounts (aspec/architecture/security.md): the
        // JSON-RPC bytes ride the exact stdio pipes `-i` already wires up.
        args.push("-i".into());
    } else if options.interactive {
        // Interactive runs always allocate a PTY. When a seeded prompt is also
        // present, the prompt is appended as a positional argv arg below so the
        // agent receives it without piping; stdin stays inherited for the user.
        args.push("-it".into());
    } else if options.seeded_prompt.is_some() {
        // Headless with a seeded prompt: pipe stdin so we can write the
        // prompt, then close it. No PTY — allocating one fails when there is no
        // host TTY (ENOTTY / "Inappropriate ioctl for device").
        args.push("-i".into());
    }

    args.push("--name".into());
    args.push(name.0.clone());

    // Standard awman label so `list_running` can filter.
    args.push("--label".into());
    args.push(AWMAN_LABEL.into());

    // Caller-supplied labels — emitted one `--label key=value` each, in the
    // order they were ingested, immediately after the hardcoded `awman=true`.
    // Lets `list_running` attribute containers to a specific awman session
    // (`awman.session=<id>`) and squad mark its background agents
    // (`awman.squad.task=<name>`). These are for human `docker ps`
    // inspection only — awman never reads a label back.
    for (key, value) in &options.labels {
        args.push("--label".into());
        args.push(format!("{key}={value}"));
    }

    // Workspace exclusions (WI 0177): the plan identity and the excluded
    // directories, so reuse and attach can tell what this container enforces.
    // Nothing is emitted without rules.
    let exclusions = super::exclusion_mounts::render(options)?;
    for (key, value) in &exclusions.labels {
        args.push("--label".into());
        args.push(format!("{key}={value}"));
    }

    // awman's own Docker network; see `docker_network`.
    if let Some(network) = &options.network {
        args.push("--network".into());
        args.push(network.clone());
    }

    // The host by name. Docker writes the entry into the /etc/hosts it mounts
    // over the image's own, so an image cannot replace it.
    if options.host_access {
        args.push("--add-host".into());
        args.push(format!(
            "{}:host-gateway",
            crate::data::config::host_access::HOST_NAME
        ));
    }

    // Working dir.
    if let Some(wd) = &options.working_dir {
        args.push("-w".into());
        args.push(wd.display().to_string());
    }

    // Parent tmpfs before nested prompt file binds. Docker orders mounts by
    // destination depth as well, so the prompt under /tmp remains visible.
    for path in &options.tmpfs {
        args.push("--tmpfs".into());
        args.push(if options.tmpfs_bare_paths {
            path.display().to_string()
        } else {
            format!("{}:rw,exec,nosuid,nodev,mode=1777", path.display())
        });
    }

    // Overlays / volume mounts, parents before children: a skill mounted
    // inside the agent's settings directory must not be hidden by that
    // directory's later mount. Docker sorts by destination itself; the Apple
    // runtime mounts in argv order.
    //
    // An excluded directory is replaced after the bind that owns it and
    // before any granted mount inside it: bind, private tmpfs, then the
    // grant. The tmpfs is created empty by the runtime for this container
    // only; no host path is named, so nothing is copied in or written back.
    let mut overlays: Vec<_> = options.overlays.iter().collect();
    overlays.sort_by(|a, b| a.container_path.cmp(&b.container_path));
    let (inside, outside): (Vec<_>, Vec<_>) = overlays
        .into_iter()
        .partition(|overlay| exclusions.is_inside(&overlay.container_path));
    let bind = |args: &mut Vec<String>, overlay: &OverlaySpec| {
        args.push("-v".into());
        let suffix = match overlay.permission {
            crate::engine::container::options::OverlayPermission::ReadOnly => ":ro",
            crate::engine::container::options::OverlayPermission::ReadWrite => "",
        };
        args.push(format!(
            "{}:{}{}",
            overlay.host_path.display(),
            overlay.container_path.display(),
            suffix,
        ));
    };
    for overlay in outside {
        bind(&mut args, overlay);
    }
    for mount in &exclusions.tmpfs {
        args.push("--tmpfs".into());
        args.push(mount.clone());
    }
    for overlay in inside {
        bind(&mut args, overlay);
    }

    // Env passthrough — only emit when the variable resolves on the host. Like
    // the credential block just below, this is name-only (`-e NAME`): argv is
    // world-readable through `/proc/<pid>/cmdline` (or `ps`), so a host value
    // that may be a secret must never be written into it. The value reaches the
    // container the way an agent credential's does — it is set on the spawned
    // CLI child's own environment (see [`resolve_env_passthrough`] and the
    // spawn paths in `process.rs`), and the container-runtime CLI resolves a
    // name-only `-e` from its own process env.
    //
    // The gate is `host_var`, not `std::env::var`: inside the squad daemon a
    // task's `env()` value arrives over the authenticated socket and lives in
    // the Layer 0 daemon overlay, never in the daemon's real process
    // environment. Gating on `std::env::var` there emits no `-e` at all and the
    // container starts silently without the variable — the regression WI 0116
    // exists to end. Injecting the resolved value onto the child is what makes
    // the overlay case work, because ambient inheritance cannot.
    for (name, _) in resolve_env_passthrough(options) {
        args.push("-e".into());
        args.push(name);
    }
    // Env literals — unlike env_passthrough above, these keep the `KEY=VALUE`
    // form. Literal values are constants awman itself supplies, never a user secret, so there is nothing here
    // that argv's world-readability could expose.
    // Host-terminal variables are dropped and TERM/COLORTERM normalised here
    // (WI 0141 §3). Every env source (passthrough, literals, credentials,
    // the system-prompt variable) passes the same screen.
    if let Some(notice) = host_terminal_env_notice(options) {
        tracing::warn!("{notice}");
    }
    for (key, value) in scrubbed_env_literals(options) {
        args.push("-e".into());
        args.push(format!("{key}={value}"));
    }
    // Agent credentials are env-vars by another name. Emit the NAME ONLY
    // (`-e KEY`); the value is set on the spawned CLI child's own environment
    // (see the spawn paths below) and the container-runtime CLI resolves a
    // name-only `-e` from its process env. This keeps the secret value out of
    // the argument vector, so it never appears in `ps` / `/proc/<pid>/cmdline`
    // while the client process runs. Both the docker CLI and the Apple
    // `container` CLI (which shares this argv builder) support this form.
    for (k, _v) in screened_agent_credentials(options) {
        args.push("-e".into());
        args.push(k);
    }

    // Allow Docker socket: mount and add docker group.
    if options.allow_docker {
        let socket = docker_socket_path();
        let s = socket.to_string_lossy().to_string();
        #[cfg(target_os = "windows")]
        {
            args.push("--mount".into());
            args.push(format!("type=npipe,source={},target={}", s, s));
        }
        #[cfg(not(target_os = "windows"))]
        {
            args.push("-v".into());
            args.push(format!("{s}:{s}"));
            // Add the host's docker group GID so the container user can talk
            // to the daemon. Best-effort: skip when the group can't be found.
            if let Some(gid) = host_docker_group_gid() {
                args.push("--group-add".into());
                args.push(gid.to_string());
            }
        }
    }

    // Container CPU/memory limits.
    if let Some(cpu) = options.cpu {
        args.push("--cpus".into());
        args.push(format!("{}", cpu.0));
    }
    if let Some(mem) = options.memory {
        args.push("--memory".into());
        args.push(format!("{}m", mem.0));
    }

    // System prompt file: Docker-side mount (before the image arg).
    if let Some((host_path, container_path, _flag)) = &options.system_prompt_file {
        args.push("-v".into());
        args.push(format!(
            "{}:{}:ro",
            host_path.display(),
            container_path.display(),
        ));
    }

    // System prompt env file: Docker-side mount + env var (before the image arg).
    if let Some((env_var, host_path, container_path)) = &options.system_prompt_env_file {
        args.push("-v".into());
        args.push(format!(
            "{}:{}:ro",
            host_path.display(),
            container_path.display(),
        ));
        // The variable name comes from an agent definition: screened like
        // every other env source (WI 0141 §3).
        if !is_screened_run_var(env_var) {
            args.push("-e".into());
            args.push(format!("{}={}", env_var, container_path.display()));
        }
    }

    // The image is the final positional arg.
    args.push(image.0.clone());

    // Entrypoint / agent argv at the end.
    if let Some(ep) = &options.entrypoint {
        for piece in &ep.0 {
            args.push(piece.clone());
        }
    }

    // The agent's own argv tail, shared with Apple (same builder) and builtin.
    // ACP launches are complete at the entrypoint (`cline --acp`): everything an
    // ACP agent needs travels over the JSON-RPC channel, so the tail carries
    // only the user's own `agents.flags`.
    // A tool list the agent has no flag for refuses the launch (fail closed).
    Ok(AgentArgv::from_options(options)?.append_to(args))
}

fn parse_stats_line(line: &str, fallback_name: &str) -> Result<AgentStats, EngineError> {
    // Format: "name|cpu%|memUsage" e.g. "awman-x|2.31%|123MiB / 4GiB"
    let parts: Vec<&str> = line.splitn(3, '|').collect();
    if parts.len() < 3 {
        return Err(EngineError::Container(format!(
            "unparseable docker stats line: {line:?}"
        )));
    }
    let name = if parts[0].is_empty() {
        fallback_name.to_string()
    } else {
        parts[0].to_string()
    };
    let invalid = || EngineError::Container(format!("unparseable docker stats line: {line:?}"));
    let cpu_percent = parse_cpu_percent(parts[1]).ok_or_else(invalid)?;
    let memory_mb = parse_memory_mb(parts[2]).ok_or_else(invalid)?;
    Ok(AgentStats {
        name,
        cpu_percent,
        memory_mb,
    })
}

fn parse_cpu_percent(s: &str) -> Option<f64> {
    let value = s.trim().trim_end_matches('%').parse::<f64>().ok()?;
    (value.is_finite() && value >= 0.0).then_some(value)
}

fn parse_memory_mb(s: &str) -> Option<f64> {
    let raw = s.split('/').next().unwrap_or("").trim();
    let (num_str, unit) = raw
        .find(|c: char| c.is_alphabetic())
        .map(|i| raw.split_at(i))
        .unwrap_or((raw, ""));
    let n: f64 = num_str.trim().parse().ok()?;
    if !n.is_finite() || n < 0.0 {
        return None;
    }
    let value = match unit.trim().to_ascii_uppercase().as_str() {
        "B" => n / 1_048_576.0,
        "KB" | "KIB" => n / 1024.0,
        "MB" | "MIB" => n,
        "GB" | "GIB" => n * 1024.0,
        "TB" | "TIB" => n * 1024.0 * 1024.0,
        _ => return None,
    };
    value.is_finite().then_some(value)
}

#[cfg(test)]
mod stats_tests {
    use super::*;

    #[test]
    fn unavailable_metrics_are_not_reported_as_measured_zero() {
        let handle = AgentHandle {
            id: "c1".into(),
            name: "awman-test".into(),
            image_tag: "test".into(),
            started_at: chrono::Utc::now(),
        };
        for line in [
            "awman-test|--|--",
            "awman-test||0B / 0B",
            "awman-test|NaN%|0B / 0B",
            "awman-test|inf%|0B / 0B",
            "awman-test|-1%|0B / 0B",
            "awman-test|0%|-1MiB / 1GiB",
            "awman-test|0%|1unknown / 1GiB",
            "awman-test|0%| / 1GiB",
        ] {
            let stats = parse_stats_line(line, &handle.name);
            assert!(stats.is_err(), "{line}: {stats:?}");
            let detail = crate::engine::agent_runtime::execution::default_detail(&handle, stats);
            assert_eq!((detail.cpu_percent, detail.memory_mb), (None, None));
        }
        let zero = parse_stats_line("awman-test|0.0%|0B / 0B", "fallback").unwrap();
        assert_eq!((zero.cpu_percent, zero.memory_mb), (0.0, 0.0));
        let measured = parse_stats_line("|2.31%|123MiB / 4GiB", "fallback").unwrap();
        assert_eq!(measured.name, "fallback");
        assert_eq!((measured.cpu_percent, measured.memory_mb), (2.31, 123.0));
    }
}

fn docker_socket_path() -> PathBuf {
    #[cfg(target_os = "windows")]
    {
        PathBuf::from(r"\\.\pipe\docker_engine")
    }
    #[cfg(not(target_os = "windows"))]
    {
        PathBuf::from("/var/run/docker.sock")
    }
}

/// Best-effort lookup of the host's `docker` group GID by parsing
/// `/etc/group`. Returns `None` when the group is absent (rootless docker,
/// macOS Docker Desktop where the socket is owned by the user, etc.).
#[cfg(not(target_os = "windows"))]
fn host_docker_group_gid() -> Option<u32> {
    let contents = std::fs::read_to_string("/etc/group").ok()?;
    for line in contents.lines() {
        // Format: name:passwd:gid:user_list
        let mut parts = line.splitn(4, ':');
        let name = parts.next()?;
        if name != "docker" {
            continue;
        }
        let _passwd = parts.next()?;
        let gid_str = parts.next()?;
        if let Ok(gid) = gid_str.parse::<u32>() {
            return Some(gid);
        }
    }
    None
}

/// Clear O_NONBLOCK from stdin/stdout/stderr after an interactive Docker run.
///
/// Docker's `-it` flag sets O_NONBLOCK on the inherited stdio fds and does not
/// reliably restore them on exit. Without this, the next read/write returns
/// EAGAIN ("Resource temporarily unavailable", os error 35 on macOS / 11 on
/// Linux).
///
/// This is the Docker backend's `process::PostWaitHook`: `ContainerCli::DOCKER`
/// names it, and `ContainerExecution::wait_blocking` runs it after every piped
/// child exits. Apple's `container` leaves the fds alone and uses
/// `process::no_post_wait`. A no-op off Unix, so the hook type stays a plain
/// `fn()` on every platform.
pub(super) fn clear_stdio_nonblocking() {
    #[cfg(unix)]
    {
        use nix::fcntl::{fcntl, FcntlArg, OFlag};
        fn clear_fd(fd: impl std::os::fd::AsFd) {
            if let Ok(flags) = fcntl(&fd, FcntlArg::F_GETFL) {
                let mut o = OFlag::from_bits_truncate(flags);
                if o.contains(OFlag::O_NONBLOCK) {
                    o.remove(OFlag::O_NONBLOCK);
                    let _ = fcntl(&fd, FcntlArg::F_SETFL(o));
                }
            }
        }
        clear_fd(std::io::stdin());
        clear_fd(std::io::stdout());
        clear_fd(std::io::stderr());
    }
}

#[cfg(test)]
mod command_secrets_tests {
    use super::*;
    use crate::data::secret::{CommandSecrets, SecretString};
    use crate::engine::agent::AgentRunOptions;
    use crate::engine::container::ContainerOption;
    use std::sync::Arc;

    #[test]
    fn caller_secret_overrides_cannot_configure_the_runtime_client() {
        for name in [
            "DOCKER_HOST",
            "DOCKER_CONTEXT",
            "DOCKER_CONFIG",
            "CONTAINER_HOST",
            "LD_PRELOAD",
            "DYLD_INSERT_LIBRARIES",
            "SSH_ASKPASS",
            "PYTHONPATH",
            "NODE_OPTIONS",
            "PATH",
            "HTTP_PROXY",
            "HTTPS_PROXY",
            "TERM",
            "TMUX",
        ] {
            let error = ResolvedContainerOptions::resolve([ContainerOption::EnvOverride {
                key: name.into(),
                value: SecretString::new("private-runtime-override"),
            }])
            .unwrap_err();
            assert!(error.to_string().contains(name));
            assert!(!format!("{error:?}").contains("private-runtime-override"));
        }
    }

    #[test]
    fn requested_command_secrets_override_host_env_with_name_only_runtime_argv() {
        let secrets = Arc::new(
            CommandSecrets::new([
                ("TOKEN".into(), SecretString::new("test-secret-container")),
                (
                    "UNREQUESTED".into(),
                    SecretString::new("test-secret-unrequested"),
                ),
            ])
            .unwrap(),
        );
        let run = AgentRunOptions {
            command_secrets: Some(secrets),
            env_passthrough: Some(vec!["TOKEN".into(), "HOST_ONLY".into()]),
            ..Default::default()
        };
        let options = ResolvedContainerOptions {
            host_env: Some(crate::data::config::env::EnvSnapshot::with_overrides([
                ("TOKEN", "host-token"),
                ("HOST_ONLY", "host-value"),
            ])),
            env_passthrough: vec![
                crate::engine::container::options::EnvVar("TOKEN".into()),
                crate::engine::container::options::EnvVar("HOST_ONLY".into()),
            ],
            env_overrides: run.secret_env(),
            ..Default::default()
        };
        let values = resolve_env_passthrough(&options);
        assert_eq!(
            values.iter().find(|(name, _)| name == "TOKEN").unwrap().1,
            "test-secret-container"
        );
        assert!(values
            .iter()
            .any(|(name, value)| name == "HOST_ONLY" && value == "host-value"));
        assert!(!values.iter().any(|(name, _)| name == "UNREQUESTED"));
        let args = build_run_argv(
            &ContainerName("test-container".into()),
            &ImageRef("test-image".into()),
            &options,
        )
        .unwrap();
        assert!(args.windows(2).any(|pair| pair == ["-e", "TOKEN"]));
        assert!(!format!("{args:?} {options:?}").contains("test-secret"));
    }

    #[test]
    fn private_env_overlay_suppresses_host_provider_credentials_even_without_host_env() {
        use crate::engine::container::options::{ContainerOption, EnvVar};
        let options = ResolvedContainerOptions::resolve_in(
            [
                ContainerOption::EnvPassthrough(EnvVar("ANTHROPIC_API_KEY".into())),
                ContainerOption::EnvOverride {
                    key: "ANTHROPIC_API_KEY".into(),
                    value: SecretString::new("test-secret-caller-provider"),
                },
                ContainerOption::AgentCredentials {
                    env_vars: vec![(
                        "CLAUDE_CODE_OAUTH_TOKEN".into(),
                        "test-secret-host-provider".into(),
                    )],
                },
            ],
            &crate::data::config::env::EnvSnapshot::with_overrides(
                std::iter::empty::<(&str, &str)>(),
            ),
        )
        .unwrap();
        assert!(options.agent_credentials.is_empty());
        assert_eq!(
            resolve_env_passthrough(&options),
            [(
                "ANTHROPIC_API_KEY".into(),
                "test-secret-caller-provider".into()
            )]
        );
    }
}

#[cfg(test)]
mod mount_order_tests {
    use super::*;
    use crate::engine::container::options::{OverlayPermission, OverlaySpec};

    /// A skill nested in the agent's settings directory is mounted after it
    /// (the Apple runtime applies mounts in argv order), whatever the host
    /// paths sort as: a skill under `/Users` precedes a settings copy under
    /// `/private/var` by host path.
    #[test]
    fn nested_mounts_follow_their_parent_whatever_the_host_order() {
        let mount = |host: &str, guest: &str, permission| OverlaySpec {
            host_path: host.into(),
            container_path: guest.into(),
            permission,
        };
        let options = ResolvedContainerOptions {
            overlays: vec![
                mount(
                    "/Users/me/.awman/skills/.library/kpsh/skills/alpha",
                    "/root/.claude/skills/alpha",
                    OverlayPermission::ReadOnly,
                ),
                mount(
                    "/private/var/tmp/awman-agent-settings",
                    "/root/.claude",
                    OverlayPermission::ReadWrite,
                ),
            ],
            ..Default::default()
        };
        let argv = build_run_argv(
            &ContainerName::new("test"),
            &ImageRef("test-image".into()),
            &options,
        )
        .unwrap();
        let position = |needle: &str| argv.iter().position(|a| a.ends_with(needle)).unwrap();
        assert!(position(":/root/.claude") < position(":/root/.claude/skills/alpha:ro"));
    }
}

#[cfg(test)]
mod workspace_access_tests {
    use super::*;
    use awman_test_support::{TestCase, TestSandbox};

    #[test]
    fn read_only_argv_keeps_output_context_and_nested_prompt_mounts() {
        let sandbox = TestSandbox::for_test(TestCase::component("engine::container::docker::workspace_access_tests::read_only_argv_keeps_output_context_and_nested_prompt_mounts"));
        let mut options = super::super::options::workspace_access_tests::options(&sandbox);
        let prompt = sandbox.root().join("prompt");
        std::fs::write(&prompt, "Review the code").unwrap();
        options.system_prompt_file = Some((
            prompt.clone(),
            "/tmp/awman-ctx-prompt-test".into(),
            "--system-prompt".into(),
        ));
        let argv = build_run_argv(
            &ContainerName::new("test"),
            options.image.as_ref().unwrap(),
            &options,
        )
        .unwrap();
        assert!(argv.contains(&format!("{}:/workspace:ro", sandbox.work().display())));
        assert!(argv
            .windows(2)
            .any(|p| p == ["--tmpfs", "/tmp:rw,exec,nosuid,nodev,mode=1777"]));
        assert!(argv.contains(&format!(
            "{}:/awman/output",
            sandbox.root().join("output").display()
        )));
        assert!(argv.contains(&format!(
            "{}:/awman/context/repo",
            sandbox.root().join("context").display()
        )));
        assert!(argv.contains(&format!(
            "{}:/tmp/awman-ctx-prompt-test:ro",
            prompt.display()
        )));
        options.tmpfs.clear();
        assert!(build_run_argv(
            &ContainerName::new("test"),
            options.image.as_ref().unwrap(),
            &options
        )
        .is_err());
    }
}
