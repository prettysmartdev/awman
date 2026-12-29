//! Apple Containers backend — `pub(super)`. Same shape as Docker; the Apple
//! `container` CLI is a near-drop-in replacement (it shares the docker `run`
//! / `list` / `stats` / `stop` surface).

use std::collections::HashMap;

use crate::data::message::UserMessageSink;
use crate::engine::agent_runtime::background::ExecOutput;
use crate::engine::agent_runtime::{
    Capabilities, ImageImportRequest, ImportedImage, StopOutcome, StopRequest,
};
use crate::engine::container::runtime::{ContainerImageInfo, CONTAINER_CAPABILITIES};
use crate::engine::container::{background, host_cli_backend};

use std::process::Stdio;

use crate::data::session::{AgentHandle, Session};
use crate::engine::agent_runtime::execution::{AgentInstance, AgentStats};
use crate::engine::container::attach_socket::AttachSocketGuard;
use crate::engine::container::backend::ContainerBackend;
use crate::engine::container::options::{ContainerName, ResolvedContainerOptions};
use crate::engine::container::process::{AttachHookCtx, ContainerCli, ContainerInstance};
use crate::engine::credential_refresh::register_container_leases;
use crate::engine::error::EngineError;

/// Extract the container name from an Apple Containers JSON row.
///
/// Apple's schema uses `configuration.id` as the container name/identifier
/// (there is no separate short hex ID). Falls back to Docker-style fields
/// for forward-compatibility.
pub(crate) fn extract_apple_name(row: &serde_json::Value) -> String {
    if let Some(id) = row
        .get("configuration")
        .and_then(|c| c.get("id"))
        .and_then(|v| v.as_str())
    {
        return id.to_string();
    }
    let val = row
        .get("Names")
        .or_else(|| row.get("Name"))
        .or_else(|| row.get("name"));
    match val {
        Some(v) if v.is_array() => v
            .as_array()
            .and_then(|a| a.first())
            .and_then(|s| s.as_str())
            .map(|s| s.trim_start_matches('/'))
            .unwrap_or_default()
            .to_string(),
        Some(v) => v
            .as_str()
            .map(|s| s.trim_start_matches('/'))
            .unwrap_or_default()
            .to_string(),
        None => String::new(),
    }
}

/// Extract the image reference from an Apple Containers JSON row.
///
/// Apple stores the image as `configuration.image` (an object); we serialize
/// it for display. Falls back to Docker-style string `Image`/`image` fields.
pub(crate) fn extract_apple_image(row: &serde_json::Value) -> String {
    if let Some(img_obj) = row.get("configuration").and_then(|c| c.get("image")) {
        if let Some(s) = img_obj.as_str() {
            return s.to_string();
        }
        // Apple Containers stores the image name in descriptor.annotations.
        if let Some(s) = img_obj
            .get("descriptor")
            .and_then(|d| d.get("annotations"))
            .and_then(|a| a.get("com.apple.containerization.image.name"))
            .and_then(|v| v.as_str())
        {
            return s.to_string();
        }
        // Apple Containers uses "reference" for a full OCI image reference string.
        if let Some(s) = img_obj.get("reference").and_then(|v| v.as_str()) {
            return s.to_string();
        }
        if let Some(repo) = img_obj.get("repository").and_then(|v| v.as_str()) {
            return match img_obj.get("tag").and_then(|v| v.as_str()) {
                Some(tag) if !tag.is_empty() => format!("{repo}:{tag}"),
                _ => repo.to_string(),
            };
        }
        return serde_json::to_string(img_obj).unwrap_or_default();
    }
    row.get("Image")
        .or_else(|| row.get("image"))
        .and_then(|v| v.as_str())
        .unwrap_or_default()
        .to_string()
}

/// Extract the started-at timestamp from an Apple Containers JSON row.
///
/// Apple uses `startedDate` (float epoch seconds). Falls back to
/// Docker-style `CreatedAt`/`Created` RFC3339 strings.
fn extract_apple_started_at(row: &serde_json::Value) -> awman_time::DateTime<awman_time::Utc> {
    if let Some(ts) = row.get("startedDate").and_then(|v| v.as_f64()) {
        let secs = ts as i64;
        let nanos = ((ts - secs as f64) * 1_000_000_000.0) as u32;
        if let Some(dt) = awman_time::DateTime::from_timestamp(secs, nanos) {
            return dt;
        }
    }
    row.get("CreatedAt")
        .or_else(|| row.get("Created"))
        .or_else(|| row.get("created"))
        .and_then(|v| v.as_str())
        .and_then(|s| awman_time::DateTime::parse_from_rfc3339(s).ok())
        .map(|d| d.with_timezone(&awman_time::Utc))
        .unwrap_or(awman_time::DateTime::<awman_time::Utc>::UNIX_EPOCH)
}

/// Check whether the row represents a running container.
///
/// Apple uses a `status` field: "running" | "stopped" | "stopping" | "unknown".
/// If absent (Docker-style output from `ps`), assume running.
fn is_apple_running(row: &serde_json::Value) -> bool {
    match row.get("status").and_then(|v| v.as_str()) {
        // Paused, stopping and unknown states cannot prove shutdown. Keep
        // them visible to lifecycle reconciliation until terminal is known.
        Some(s) => !matches!(s, "stopped" | "exited" | "dead"),
        None => true,
    }
}

/// Rows of `container list --format json` output: an array, or one object
/// per line. Anything else is not a listing.
pub(crate) fn parse_apple_listing(stdout: &str) -> Option<Vec<serde_json::Value>> {
    let rows = match serde_json::from_str::<Vec<serde_json::Value>>(stdout) {
        Ok(rows) => rows,
        Err(_) if stdout.trim().is_empty() => return None,
        Err(_) => stdout
            .lines()
            .map(serde_json::from_str)
            .collect::<Result<_, _>>()
            .ok()?,
    };
    rows.iter()
        .all(serde_json::Value::is_object)
        .then_some(rows)
}

/// [`parse_apple_listing`] for lifecycle decisions: output that is not a
/// listing leaves shutdown unconfirmed.
fn apple_listing_rows(stdout: &str) -> Result<Vec<serde_json::Value>, EngineError> {
    parse_apple_listing(stdout).ok_or_else(|| {
        EngineError::Container(
            "container list returned invalid state; shutdown is unconfirmed".into(),
        )
    })
}

/// [`ContainerCli::exists`] for Apple Containers, whose id is the name.
pub(super) fn container_exists(
    cli: &ContainerCli,
    id: &str,
    timeout: std::time::Duration,
) -> Result<bool, EngineError> {
    let output = crate::engine::host_cli::checked_output(
        cli.command().args(["list", "--all", "--format", "json"]),
        cli.bin,
        timeout,
    )?;
    let rows = apple_listing_rows(&String::from_utf8_lossy(&output.stdout))?;
    Ok(rows.iter().any(|row| extract_apple_name(row) == id))
}

/// Check whether the row's name matches awman container patterns.
fn is_awman_container(name: &str) -> bool {
    name.starts_with("awman-")
}

/// Which containers of a listing [`apple_handles`] keeps.
#[derive(Clone, Copy)]
enum AppleStates {
    /// Every one that is not known to have ended.
    Running,
    /// Only those that have ended.
    Ended,
    Every,
}

/// The awman containers among listing `rows` in the wanted states. When `name_prefix` is `Some`, additionally
/// require the container name to start with it — Apple has no server-side
/// name filter, so name-prefix discovery is done here, client-side.
fn apple_handles(
    rows: Vec<serde_json::Value>,
    name_prefix: Option<&str>,
    states: AppleStates,
) -> Vec<AgentHandle> {
    let mut handles = Vec::new();
    for row in rows {
        let wanted = match states {
            AppleStates::Running => is_apple_running(&row),
            AppleStates::Ended => !is_apple_running(&row),
            AppleStates::Every => true,
        };
        if !wanted {
            continue;
        }
        let name = extract_apple_name(&row);
        if !is_awman_container(&name) {
            continue;
        }
        if let Some(prefix) = name_prefix {
            if !name.starts_with(prefix) {
                continue;
            }
        }
        let id = name.clone();
        let image_tag = extract_apple_image(&row);
        let started_at = extract_apple_started_at(&row);
        if id.is_empty() && name.is_empty() {
            continue;
        }
        handles.push(AgentHandle {
            id,
            image_tag,
            name,
            started_at,
        });
    }
    handles
}

#[derive(Debug, Default)]
pub(super) struct AppleBackend {
    env: Option<crate::data::config::env::EnvSnapshot>,
}

impl AppleBackend {
    pub(super) fn new(env: crate::data::config::env::EnvSnapshot) -> Self {
        Self { env: Some(env) }
    }
    fn cli(&self) -> ContainerCli {
        let cli = ContainerCli::APPLE;
        match &self.env {
            Some(env) => cli.in_env(env.clone()),
            None => cli,
        }
    }

    /// Every container, running or stopped, from a validated listing:
    /// lifecycle and project decisions rely on it.
    fn list_all_rows(&self) -> Result<Vec<serde_json::Value>, EngineError> {
        let output = crate::engine::host_cli::checked_output(
            self.cli()
                .command()
                .args(["list", "--all", "--format", "json"]),
            "container",
            crate::engine::host_cli::CLI_TIMEOUT,
        )?;
        if !output.status.success() {
            return Err(EngineError::Container("container list --all failed".into()));
        }
        apple_listing_rows(&String::from_utf8_lossy(&output.stdout))
    }

    /// The running containers, best effort: a row that does not parse is
    /// skipped.
    fn list_running_rows(&self) -> Result<Vec<serde_json::Value>, EngineError> {
        let output = crate::engine::host_cli::checked_output(
            self.cli()
                .command()
                .args(["list", "--format", "json"])
                .stdout(Stdio::piped())
                .stderr(Stdio::null()),
            "container",
            crate::engine::host_cli::CLI_TIMEOUT,
        )?;
        let stdout = String::from_utf8_lossy(&output.stdout);
        Ok(parse_apple_listing(&stdout).unwrap_or_else(|| {
            stdout
                .lines()
                .filter_map(|line| serde_json::from_str(line).ok())
                .collect()
        }))
    }
}

/// Whether any listed container (running or stopped) carries `awman.project`.
fn apple_listing_has_project(rows: &[serde_json::Value], project: &str) -> bool {
    rows.iter()
        .any(|row| apple_label(row, "awman.project") == Some(project))
}

/// The value of a listed container's label.
fn apple_label<'a>(row: &'a serde_json::Value, key: &str) -> Option<&'a str> {
    row.pointer("/configuration/labels")?.get(key)?.as_str()
}

/// The `appRoot` row of `container system status`: one store per user,
/// distinct for another install or app root.
fn apple_app_root(status: &str) -> Option<String> {
    status.lines().find_map(|line| {
        let (field, value) = line.trim().split_once(char::is_whitespace)?;
        (field == "appRoot")
            .then(|| value.trim().to_owned())
            .filter(|value| !value.is_empty())
    })
}

impl ContainerBackend for AppleBackend {
    fn project_resources_present(
        &self,
        project_id: crate::data::project::ProjectId,
    ) -> Result<bool, EngineError> {
        let rows = self.list_all_rows()?;
        Ok(apple_listing_has_project(&rows, &project_id.to_string()))
    }
    /// Apple's CLI has no option that adds a host entry to one container, so
    /// `host.awman.internal` does not resolve there.
    fn host_access_address(&self) -> Result<Option<std::net::IpAddr>, EngineError> {
        Ok(None)
    }
    /// The container store's app root: crash recovery accepts runtime
    /// absence only from the same store that recorded the launch.
    fn launch_cli(&self) -> Option<std::path::PathBuf> {
        Some(self.cli().program())
    }
    fn project_runtime_endpoint(&self) -> Result<String, EngineError> {
        let output = crate::engine::host_cli::checked_output(
            self.cli().command().args(["system", "status"]),
            "container",
            crate::engine::host_cli::CLI_TIMEOUT,
        )?;
        if !output.status.success() {
            return Err(EngineError::Container(
                "container system status failed".into(),
            ));
        }
        apple_app_root(&String::from_utf8_lossy(&output.stdout))
            .map(|root| format!("apple:{root}"))
            .ok_or_else(|| EngineError::Container("container system status has no appRoot".into()))
    }
    host_cli_backend::host_cli_build_backend_ops!();
    /// Apple container IDs are names: there is no atomic identity boundary
    /// between checking the owner label and removing, so removal by observed
    /// generation is refused rather than performed by name.
    fn remove_agent_checked(
        &self,
        _handle: &AgentHandle,
        _execution: &str,
    ) -> Result<(), EngineError> {
        Err(EngineError::NotImplemented(
            "identity-checked agent removal",
        ))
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
        if options.allow_docker {
            return Err(EngineError::UnsupportedOnRuntime {
                runtime: self.display_name(),
                operation: "docker()",
            });
        }
        options.validate_read_only_workspace()?;
        options.require_protected_git_view(self.protected_git_view(), self.name())?;
        // Apple's --tmpfs accepts a destination, rather than Docker's
        // destination:options syntax. See apple/container docs/volumes.md.
        self.capabilities()
            .require_workspace_exclusions(&options.workspace_exclusions, self.name())?;
        options.tmpfs_bare_paths = true;
        // `container run` has no option for a host entry.
        options.host_access = false;
        if options.host_env.is_none() {
            options.host_env = self.env.clone();
        }
        let cli = options
            .host_env
            .as_ref()
            .map(|env| self.cli().in_env(env.clone()))
            .unwrap_or_else(|| self.cli());
        let image = options.image.clone().ok_or_else(|| {
            EngineError::ConflictingOptions("missing required Image option".into())
        })?;
        let name = options.name.clone().unwrap_or_else(|| {
            ContainerName::new(crate::engine::container::naming::generate_container_name())
        });
        // Refuse a launch whose agent argv cannot be built (a tool list the
        // agent has no flag for) before any lease or child exists.
        crate::engine::container::agent_argv::AgentArgv::from_options(&options)?;
        // Register a refresh lease for every file-delivered credential BEFORE
        // the container is built and its child spawned — the single choke point
        // (INV-6). No-op for every launch that carries no such credential.
        let leases = register_container_leases(&options, &name.0);
        // Apple's CLI has no `attach` verb, so the launching process must
        // serve the container's PTY itself; `serve_attach_socket` is that hook.
        Ok(Box::new(ContainerInstance::new(
            cli,
            image,
            name,
            options,
            leases,
            Some(serve_attach_socket),
        )))
    }

    fn list_running(&self, _session: &Session) -> Result<Vec<AgentHandle>, EngineError> {
        Ok(apple_handles(
            self.list_running_rows()?,
            None,
            AppleStates::Running,
        ))
    }

    fn list_running_all(&self) -> Result<Vec<AgentHandle>, EngineError> {
        Ok(apple_handles(
            self.list_all_rows()?,
            None,
            AppleStates::Running,
        ))
    }

    fn stats(&self, handle: &AgentHandle) -> Result<AgentStats, EngineError> {
        let take_sample = |name: &str| -> Result<(u64, u64), EngineError> {
            let out = crate::engine::host_cli::checked_output(
                self.cli()
                    .command()
                    .args(["stats", "--no-stream", "--format", "json", name])
                    .stdout(Stdio::piped())
                    .stderr(Stdio::null()),
                "container",
                crate::engine::host_cli::CLI_TIMEOUT,
            )?;
            if !out.status.success() {
                return Err(EngineError::Container(format!(
                    "container stats failed for {}",
                    name
                )));
            }
            let stdout = String::from_utf8_lossy(&out.stdout);
            let value: serde_json::Value = serde_json::from_str(stdout.trim())
                .or_else(|_| {
                    stdout
                        .lines()
                        .next()
                        .ok_or_else(|| serde_json::Error::io(std::io::Error::other("empty")))
                        .and_then(serde_json::from_str)
                })
                .map_err(|e| {
                    EngineError::Container(format!("unparseable container stats output: {e}"))
                })?;
            parse_stats_sample(&value)
        };

        let (cpu1, _) = take_sample(&handle.name)?;
        let t0 = std::time::Instant::now();
        std::thread::sleep(std::time::Duration::from_millis(200));
        let (cpu2, mem) = take_sample(&handle.name)?;
        let elapsed_usec = t0.elapsed().as_micros() as u64;

        let cpu_delta = cpu2.saturating_sub(cpu1);
        let cpu_percent = if elapsed_usec > 0 {
            (cpu_delta as f64 / elapsed_usec as f64) * 100.0
        } else {
            0.0
        };
        let memory_mb = (mem as f64) / (1024.0 * 1024.0);

        Ok(AgentStats {
            name: handle.name.clone(),
            cpu_percent,
            memory_mb,
        })
    }

    fn inspect(
        &self,
        handle: &AgentHandle,
    ) -> Result<crate::engine::agent_runtime::AgentDetail, EngineError> {
        let current = self
            .list_running_all()?
            .into_iter()
            .find(|h| h.id == handle.id)
            .ok_or_else(|| EngineError::AgentNotFound {
                id: handle.id.clone(),
            })?;
        let mut detail =
            crate::engine::agent_runtime::execution::default_detail(&current, self.stats(&current));
        detail.owner = launcher_owner(&self.cli().snapshot(), &handle.name);
        Ok(detail)
    }

    fn attach(&self, handle: &AgentHandle) -> Result<Box<dyn AgentInstance>, EngineError> {
        let owner = launcher_owner(&self.cli().snapshot(), &handle.name).ok_or_else(|| EngineError::Container(format!(
            "cannot attach to {}: launcher identity is unavailable; restart the agent with this version of awman", handle.name
        )))?;
        if !owner.alive {
            return Err(EngineError::Container(format!(
                "cannot attach to {}: its launching awman process has exited; restart the agent",
                handle.name
            )));
        }
        // Apple's `container` CLI has no `attach` subcommand, so reattach
        // goes through the awman-owned rendezvous instead: the process that
        // launched the container serves its live PTY on a per-container unix
        // socket (see `attach_socket.rs`), and this instance connects to it.
        // Docker keeps its native `docker attach`; the semantics are the same
        // either way — the real agent TTY, never a sibling shell.
        let path = crate::engine::container::attach_socket::attach_socket_path(
            &self.cli().snapshot(),
            &handle.name,
        )
        .ok_or_else(|| {
            EngineError::Container(
                "cannot resolve the attach socket directory (no home directory)".into(),
            )
        })?;
        match std::fs::metadata(&path) {
            Ok(_) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Err(EngineError::AgentTerminalStarting {
                    id: handle.id.clone(),
                });
            }
            Err(error) => return Err(EngineError::io(&path, error)),
        }
        Ok(Box::new(
            crate::engine::container::attach_socket::SocketAttachInstance {
                handle: handle.clone(),
                path,
            },
        ))
    }

    fn list_running_with_name_prefix(&self, prefix: &str) -> Result<Vec<AgentHandle>, EngineError> {
        Ok(apple_handles(
            self.list_running_rows()?,
            Some(prefix),
            AppleStates::Running,
        ))
    }

    fn list_all_with_name_prefix(&self, prefix: &str) -> Result<Vec<AgentHandle>, EngineError> {
        Ok(apple_handles(
            self.list_all_rows()?,
            Some(prefix),
            AppleStates::Every,
        ))
    }

    fn list_all_with_label(&self, key: &str, value: &str) -> Result<Vec<AgentHandle>, EngineError> {
        let mut rows = self.list_all_rows()?;
        rows.retain(|row| apple_label(row, key) == Some(value));
        Ok(apple_handles(rows, None, AppleStates::Every))
    }

    fn kind(&self) -> crate::data::config::runtime::RuntimeKind {
        crate::data::config::runtime::RuntimeKind::AppleContainers
    }

    fn name(&self) -> &'static str {
        "apple-containers"
    }

    fn display_name(&self) -> &'static str {
        "Apple Containers"
    }

    fn capabilities(&self) -> &'static Capabilities {
        &CONTAINER_CAPABILITIES
    }

    fn protected_git_view(&self) -> bool {
        true
    }

    fn reattach_after_owner_exit(&self) -> bool {
        false
    }

    fn is_available(&self) -> Result<(), EngineError> {
        host_cli_backend::cli_is_available(self.cli(), &["system", "status"])
    }

    fn resource_label(
        &self,
        handle: &AgentHandle,
        key: &str,
    ) -> Result<Option<String>, EngineError> {
        let out = host_cli_backend::cli_inspect(&self.cli(), &[], &handle.id)?;
        let value: serde_json::Value = serde_json::from_slice(&out.stdout)
            .map_err(|e| EngineError::Container(e.to_string()))?;
        // Apple Containers 0.12 answers `[]` for a container that is gone.
        if value.as_array().is_some_and(Vec::is_empty) {
            return Err(EngineError::AgentNotFound {
                id: handle.id.clone(),
            });
        }
        let row = value.as_array().and_then(|v| v.first()).unwrap_or(&value);
        let labels = row
            .pointer("/configuration/labels")
            .or_else(|| row.get("labels"))
            .ok_or_else(|| EngineError::Container("resource labels unavailable".into()))?;
        Ok(labels.get(key).and_then(|v| v.as_str()).map(str::to_owned))
    }
    fn stop(
        &self,
        handle: &AgentHandle,
        request: &StopRequest,
    ) -> Result<StopOutcome, EngineError> {
        host_cli_backend::cli_stop_and_remove(&self.cli(), &handle.id, request)
    }

    fn remove_agent(&self, id: &str) -> Result<(), EngineError> {
        host_cli_backend::cli_remove(self.cli(), "rm", id)
    }

    fn list_stopped(&self) -> Result<Vec<AgentHandle>, EngineError> {
        Ok(apple_handles(
            self.list_all_rows()?,
            None,
            AppleStates::Ended,
        ))
    }

    fn list_dangling_images(&self) -> Result<Vec<ContainerImageInfo>, EngineError> {
        // Apple's CLI has no dangling-image filter.
        Ok(Vec::new())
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
        Ok(self.inspect_image(tag)?.map(|image| image.id))
    }

    fn build_image(
        &self,
        request: &crate::engine::container::BuildRequest,
        on_line: &mut dyn FnMut(&str),
    ) -> Result<(), EngineError> {
        request.require_runtime_build()?;

        host_cli_backend::cli_build_image(self.cli(), request, on_line)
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
        super::image_metadata::remove_apple(self.cli(), id)
    }

    /// Docker and Apple Containers have no builtin launch settings; the
    /// request's `builtin_launch` is ignored.
    fn start_project_background(
        &self,
        mut options: ResolvedContainerOptions,
        _request: &crate::engine::container::background::BackgroundLaunchRequest<'_>,
    ) -> Result<String, EngineError> {
        if options.allow_docker {
            return Err(EngineError::UnsupportedOnRuntime {
                runtime: self.display_name(),
                operation: "docker()",
            });
        }
        self.capabilities()
            .require_workspace_exclusions(&options.workspace_exclusions, self.name())?;
        options.tmpfs_bare_paths = true;
        // `container run` has no option for a host entry.
        options.host_access = false;
        if options.host_env.is_none() {
            options.host_env = self.env.clone();
        }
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
        apple_image_home_dir(self.cli(), tag)
    }
}

/// Missing counters are unavailable measurements, never real zero readings.
fn parse_stats_sample(value: &serde_json::Value) -> Result<(u64, u64), EngineError> {
    let entry = match value {
        serde_json::Value::Array(rows) => rows.first(),
        _ => Some(value),
    };
    let counters = entry.and_then(|entry| {
        Some((
            entry.get("cpuUsageUsec")?.as_u64()?,
            entry.get("memoryUsageBytes")?.as_u64()?,
        ))
    });
    counters.ok_or_else(|| {
        EngineError::Container("container stats sample has missing or invalid counters".into())
    })
}

#[cfg(test)]
mod stats_tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn unavailable_counters_are_errors_and_real_zero_is_preserved() {
        for value in [
            json!(null),
            json!([]),
            json!({}),
            json!([{}]),
            json!({"cpuUsageUsec": 0}),
            json!({"memoryUsageBytes": 0}),
            json!({"cpuUsageUsec": "bad", "memoryUsageBytes": 0}),
            json!({"cpuUsageUsec": 0, "memoryUsageBytes": -1}),
        ] {
            assert!(parse_stats_sample(&value).is_err(), "{value}");
        }
        assert_eq!(
            parse_stats_sample(&json!({"cpuUsageUsec":0,"memoryUsageBytes":0})).unwrap(),
            (0, 0)
        );
        assert_eq!(
            parse_stats_sample(&json!([{"cpuUsageUsec":1234,"memoryUsageBytes":65536}])).unwrap(),
            (1234, 65536)
        );
    }
}

/// `tag`'s effective home from `container image inspect`
/// ([`super::backend::effective_image_home`]). `None` when the image is
/// missing; a CLI that cannot be run, fails or prints no image config is an
/// error.
fn apple_image_home_dir(cli: ContainerCli, tag: &str) -> Result<Option<String>, EngineError> {
    // `container image inspect` emits a JSON array of variants; the config
    // lives at `[0].variants[*].config.config`. The first variant with a
    // config matches the runtime selection for single-platform images.
    let Some(stdout) = super::image_metadata::inspect_stdout(cli, &["image", "inspect", tag])?
    else {
        return Ok(None);
    };
    let unreadable =
        |reason: String| EngineError::Container(format!("container image inspect {tag}: {reason}"));
    let arr = serde_json::from_slice::<serde_json::Value>(&stdout)
        .map_err(|e| unreadable(e.to_string()))?;
    let config = arr
        .get(0)
        .and_then(|image| image.get("variants"))
        .and_then(|v| v.as_array())
        .and_then(|variants| {
            variants
                .iter()
                .find_map(|v| v.get("config").and_then(|c| c.get("config")))
        })
        .ok_or_else(|| unreadable("no image config".into()))?;
    // The last `HOME=` wins, as the runtime applies the environment.
    let home = config
        .get("Env")
        .and_then(|v| v.as_array())
        .into_iter()
        .flatten()
        .filter_map(|entry| entry.as_str()?.strip_prefix("HOME="))
        .next_back();
    let user = config.get("User").and_then(|v| v.as_str());
    super::backend::effective_image_home(tag, home, user).map(Some)
}

/// Resize the PTY behind an attach client's resize request, guaranteeing the
/// agent receives a SIGWINCH even when the requested size equals the PTY's
/// current size.
///
/// The attach rendezvous relies on the client's initial resize as its repaint
/// trigger (see `attach_socket.rs`): the agent gets WINCH, redraws, and the
/// fresh client's screen fills. But the kernel only delivers SIGWINCH when the
/// size actually *changes* — so a client reattaching at the same terminal
/// dimensions as a previous session (the ordinary detach → reattach flow)
/// would otherwise get a silent no-op resize, no repaint, and a blank screen
/// until the agent spontaneously produced output. Bounce through an
/// off-by-one-row size first so every attach-client resize repaints.
fn resize_pty_forcing_winch(master: &dyn portable_pty::MasterPty, cols: u16, rows: u16) {
    let unchanged = master
        .get_size()
        .map(|size| size.cols == cols && size.rows == rows)
        .unwrap_or(false);
    if unchanged {
        let _ = master.resize(portable_pty::PtySize {
            rows: if rows > 1 { rows - 1 } else { rows + 1 },
            cols,
            pixel_width: 0,
            pixel_height: 0,
        });
    }
    let _ = master.resize(portable_pty::PtySize {
        rows,
        cols,
        pixel_width: 0,
        pixel_height: 0,
    });
}

/// The Apple backend's `process::AttachHook`, run once the PTY bridge is up.
///
/// Apple's `container` CLI has no attach verb, so this process — the sole
/// holder of the container's PTY — is the attach rendezvous: it serves the
/// PTY over a per-container unix socket that `AppleBackend::attach` clients
/// connect to. The shared spawn path installs the output tap on the bridge
/// (`AttachHookCtx::output_broadcast`) and hands us the stdin injector and a
/// weak PTY master; everything below this line is Apple's alone.
///
/// Returns `None` — after a warning — when the socket cannot be created. The
/// container still runs; it simply cannot be attached to.
fn serve_attach_socket(ctx: AttachHookCtx<'_>) -> Option<AttachSocketGuard> {
    let AttachHookCtx {
        env,
        terminal,
        container_name,
        output_broadcast,
        stdin_injector,
        pty_master,
    } = ctx;

    // The master reference is weak: the attach server must never keep the PTY
    // alive past the execution backend that owns it.
    let resize: std::sync::Arc<dyn Fn(u16, u16) + Send + Sync> =
        std::sync::Arc::new(move |cols, rows| {
            if let Some(master) = pty_master.upgrade() {
                if let Ok(master) = master.lock() {
                    resize_pty_forcing_winch(master.as_ref(), cols, rows);
                }
            }
        });

    let path =
        match crate::engine::container::attach_socket::attach_socket_path(env, container_name) {
            Some(path) => path,
            None => {
                tracing::warn!(
                    container = %container_name,
                    "no home directory to place the attach socket in; the container \
                     runs but cannot be attached to"
                );
                return None;
            }
        };

    crate::engine::container::attach_socket::spawn_attach_socket_server(
        &path,
        crate::engine::container::attach_socket::AttachHooks {
            terminal,
            output: output_broadcast,
            stdin: stdin_injector,
            resize,
        },
    )
    .map_err(|error| {
        tracing::warn!(
            container = %container_name,
            error = %error,
            "attach socket unavailable; the container runs but cannot be attached to"
        );
    })
    .ok()
}

fn launcher_owner(
    snapshot: &crate::data::config::env::EnvSnapshot,
    name: &str,
) -> Option<crate::engine::agent_runtime::AgentOwner> {
    crate::engine::container::attach_socket::attach_socket_path(snapshot, name)
        .and_then(|path| std::fs::read_to_string(path.with_extension("owner")).ok())
        .and_then(|pid| pid.trim().parse::<u32>().ok())
        .map(|pid| crate::engine::agent_runtime::AgentOwner {
            pid,
            alive: owner_is_alive(pid),
        })
}

fn owner_is_alive(pid: u32) -> bool {
    #[cfg(unix)]
    {
        pid > 0
            && i32::try_from(pid).ok().is_some_and(|pid| {
                matches!(
                    nix::sys::signal::kill(nix::unistd::Pid::from_raw(pid), None),
                    Ok(()) | Err(nix::errno::Errno::EPERM)
                )
            })
    }
    #[cfg(not(unix))]
    {
        let _ = pid;
        false
    }
}

#[cfg(test)]
mod workspace_access_tests {
    use super::*;
    use awman_test_support::{TestCase, TestSandbox};

    #[test]
    fn read_only_apple_launch_uses_bare_tmpfs_destination() {
        let sandbox = TestSandbox::for_test(TestCase::component("engine::container::apple::workspace_access_tests::read_only_apple_launch_uses_bare_tmpfs_destination"));
        let mut options = super::super::options::workspace_access_tests::options(&sandbox);
        // Exercise Apple's build path too: it validates and selects the bare
        // syntax without starting the CLI or registering credentials.
        let backend = AppleBackend::new(options.host_env.clone().unwrap());
        backend.build(options.clone()).unwrap();
        options.tmpfs_bare_paths = true;
        let argv = super::super::docker::build_run_argv(
            &ContainerName::new("test"),
            options.image.as_ref().unwrap(),
            &options,
        )
        .unwrap();
        assert!(argv.windows(2).any(|p| p == ["--tmpfs", "/tmp"]));
        assert!(argv.contains(&format!("{}:/workspace:ro", sandbox.work().display())));
        assert!(argv.contains(&format!(
            "{}:/awman/output",
            sandbox.root().join("output").display()
        )));
        assert!(argv.contains(&format!(
            "{}:/awman/context/repo",
            sandbox.root().join("context").display()
        )));
        options.tmpfs.clear();
        assert!(backend.build(options).is_err());
    }
}

#[cfg(test)]
mod missing_timestamp_tests {
    #[test]
    fn a_stopped_row_without_timestamp_has_stable_identity() {
        let row = serde_json::json!({"name":"awman-stopped", "status":"stopped"});
        assert_eq!(
            super::extract_apple_started_at(&row),
            awman_time::DateTime::<awman_time::Utc>::UNIX_EPOCH
        );
        assert_eq!(
            super::extract_apple_started_at(&row),
            super::extract_apple_started_at(&row)
        );
    }
}

#[cfg(test)]
mod project_inspection_tests {
    #[test]
    fn project_presence_and_store_identity_come_from_the_listing_and_status() {
        let rows = super::apple_listing_rows(
            r#"[{"configuration":{"labels":{"awman.project":"p1"}}},{"configuration":{}}]"#,
        )
        .unwrap();
        assert!(super::apple_listing_has_project(&rows, "p1"));
        assert!(!super::apple_listing_has_project(&rows, "p2"));
        let status = "FIELD   VALUE\nstatus  running\nappRoot /Users/u/Library/Application Support/com.apple.container/\n";
        assert_eq!(
            super::apple_app_root(status).as_deref(),
            Some("/Users/u/Library/Application Support/com.apple.container/")
        );
        assert_eq!(super::apple_app_root("status running\n"), None);
        assert!(super::apple_listing_rows("not json").is_err());
    }
}
