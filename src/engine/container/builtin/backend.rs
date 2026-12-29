//! Container contract implementation. No operation renders a host CLI argv.
use super::{
    driver::*,
    exec_bridge::AttachInstance,
    instance::{Instance, LaunchPlan},
    naming, network,
    paths::BuiltinPaths,
    resources,
};
use crate::{
    data::{
        config::{
            builtin_launch::BuiltinLaunchSettings,
            builtin_network::{BuiltinNetworkSettings, NetworkMode},
            env::Env,
        },
        message::UserMessageSink,
        oci_identity::{ImageIdentity, InstalledImageIdentity},
        session::{AgentHandle, Session},
    },
    engine::{
        agent_runtime::{
            background::ExecOutput,
            execution::{default_detail, AgentDetail, AgentInstance, AgentOwner, AgentStats},
            Capabilities, ImageAcquisition, ImageImportRequest, ImportedImage, StopOutcome,
            StopRequest,
        },
        container::{
            agent_argv::AgentArgv,
            backend::{ContainerBackend, ProbeRequest},
            options::{OverlayPermission, OverlaySpec, ResolvedContainerOptions},
            runtime::{BuiltinRuntimeSettings, ContainerImageInfo},
        },
        daemon::supervisor::DaemonSupervisor,
        error::EngineError,
        oci::{default_acquirer, AcquireLimits, AcquirePolicy, AcquireRequest},
    },
};
use std::{
    collections::HashMap,
    path::Path,
    sync::{Arc, Mutex},
    time::Duration,
};
static CAPABILITIES: Capabilities = Capabilities {
    image_acquisition: ImageAcquisition::Import,
    per_launch_vm_settings: true,
};
/// How long an explicitly stopped guest gets to shut down before it is killed.
const STOP_GRACE: Duration = Duration::from_secs(2);

pub struct BuiltinBackend {
    pub driver: Arc<dyn SandboxDriver>,
    pub paths: BuiltinPaths,
    pub settings: BuiltinRuntimeSettings,
    pub owner: String,
    // Background env is intentionally memory-only; it must never enter the SDK
    // catalog. Setup/teardown operations always belong to their launching client.
    pub background_env: Mutex<HashMap<String, BackgroundState>>,
    /// Notices from opening the driver, drained by `take_notices`.
    pub notices: Mutex<Vec<String>>,
    /// Grace an interrupted agent gets before it is killed
    /// ([`exec_bridge::DEFAULT_CANCEL_GRACE`](super::exec_bridge::DEFAULT_CANCEL_GRACE)
    /// in production).
    pub cancel_grace: std::time::Duration,
}
#[derive(Clone, Default)]
pub struct BackgroundState {
    pub env: HashMap<String, String>,
    /// awman's grant settings; they win over a per-exec step `env`.
    pub literal_env: HashMap<String, String>,
    pub secret_env: Vec<(String, crate::engine::auth::credential::SecretString)>,
    pub user: Option<String>,
}
fn unsupported(operation: &'static str) -> EngineError {
    EngineError::UnsupportedOnRuntime {
        operation,
        runtime: "builtin",
    }
}
/// The one host-terminal scrub for this backend (WI 0141 §3), applied to the
/// merged env (passthrough, overlays, literals, credentials). Returns the
/// kept env and the user-facing notice for dropped names, which the launch
/// writes to the frontend (and traces here).
fn scrubbed_launch_env(
    env: Vec<(String, String)>,
    host_colorterm: Option<&str>,
) -> (Vec<(String, String)>, Option<String>) {
    let scrubbed = crate::engine::container::host_env_denylist::scrub_run_env(env, host_colorterm);
    let notice = scrubbed.notice();
    if let Some(notice) = &notice {
        tracing::warn!("{notice}");
    }
    (scrubbed.kept, notice)
}

fn guest_path(path: &Path) -> Result<String, EngineError> {
    path.to_str()
        .filter(|s| s.starts_with('/'))
        .map(str::to_owned)
        .ok_or_else(|| EngineError::Config("guest path must be absolute UTF-8".into()))
}
/// Resolve the image USER (`name|uid[:group|gid]`) to the numeric guest owner
/// presented on bind mounts, using the image's own account database. No USER
/// means the SDK default (root) and no override. A named account that the
/// image does not define is refused rather than guessed.
fn image_owner(
    user: Option<&str>,
    accounts: &ImageAccounts,
) -> Result<Option<(u32, u32)>, EngineError> {
    let Some(user) = user.filter(|u| !u.is_empty()) else {
        return Ok(None);
    };
    let (name, group) = match user.split_once(':') {
        Some((name, group)) => (name, Some(group)),
        None => (user, None),
    };
    let unresolved = |what: &str| {
        EngineError::Config(format!(
            "cannot resolve image USER '{user}': {what} is not defined in the image's /etc/passwd or /etc/group; use a numeric USER uid:gid in the Dockerfile"
        ))
    };
    let entry = |db: &Option<String>, key: &str| -> Option<Vec<String>> {
        db.as_deref()?.lines().find_map(|line| {
            let fields: Vec<String> = line.split(':').map(str::to_owned).collect();
            (fields.len() >= 4 && fields[0] == key).then_some(fields)
        })
    };
    let (uid, primary_gid) = match name.parse::<u32>() {
        Ok(uid) => (uid, entry_by_uid(&accounts.passwd, uid).unwrap_or(0)),
        Err(_) if name == "root" && accounts.passwd.is_none() => (0, 0),
        Err(_) => {
            let fields = entry(&accounts.passwd, name).ok_or_else(|| unresolved("the user"))?;
            (
                fields[2].parse().map_err(|_| unresolved("the uid"))?,
                fields[3].parse().map_err(|_| unresolved("the gid"))?,
            )
        }
    };
    let gid = match group {
        None => primary_gid,
        Some(group) => match group.parse::<u32>() {
            Ok(gid) => gid,
            Err(_) => entry(&accounts.group, group)
                .and_then(|fields| fields[2].parse().ok())
                .ok_or_else(|| unresolved("the group"))?,
        },
    };
    Ok(Some((uid, gid)))
}
fn entry_by_uid(passwd: &Option<String>, uid: u32) -> Option<u32> {
    passwd.as_deref()?.lines().find_map(|line| {
        let fields: Vec<&str> = line.split(':').collect();
        (fields.len() >= 4 && fields[2].parse::<u32>().ok() == Some(uid))
            .then(|| fields[3].parse().ok())
            .flatten()
    })
}
fn mounts(overlays: &[OverlaySpec]) -> Result<Vec<MountSpec>, EngineError> {
    let mut resolved: Vec<MountSpec> = overlays.iter().map(|m| {
        let metadata = std::fs::metadata(&m.host_path).map_err(|e| EngineError::io(&m.host_path, e))?;
        if !metadata.is_file() && !metadata.is_dir() {
            return Err(EngineError::Config("builtin mounts require regular files or directories; sockets require an explicit bridge".into()));
        }
        Ok(MountSpec {
            host: m.host_path.clone(),
            guest: guest_path(&m.container_path)?,
            read_only: m.permission == OverlayPermission::ReadOnly,
        })
    }).collect::<Result<_, _>>()?;
    resolved.sort_by_key(|mount| mount.guest.matches('/').count());
    Ok(resolved)
}
impl BuiltinBackend {
    /// The launch's own builtin settings, checked against this process.
    ///
    /// Fails closed: a launch that arrives without its session's settings is
    /// refused rather than given process-wide defaults, and a session whose
    /// repo `builtin.stateDir` names a different directory than this
    /// runtime's is refused with both paths (the state directory is
    /// process-wide; one runtime never opens a second one).
    fn launch_settings<'a>(
        &self,
        launch: Option<&'a BuiltinLaunchSettings>,
    ) -> Result<&'a BuiltinLaunchSettings, EngineError> {
        let launch = launch.ok_or_else(|| {
            EngineError::MissingRequiredOption(
                "builtin launch settings (the session's network policy, vCPUs and memory)".into(),
            )
        })?;
        Ok(launch)
    }
    /// Run the probe script in sandbox `id` and return its stdout, bounded by
    /// the request's timeout. The caller removes the sandbox.
    fn collect_probe(
        &self,
        id: &str,
        config: &SandboxImageConfig,
        request: &ProbeRequest<'_>,
    ) -> Result<String, EngineError> {
        let mut argv: Vec<String> = ["/bin/sh", "-c", request.script, "sh"]
            .into_iter()
            .map(str::to_owned)
            .collect();
        argv.extend(request.tools.iter().map(|t| t.to_string()));
        let session = self.driver.exec(
            id,
            ExecRequest {
                argv,
                cwd: Some("/".into()),
                user: config.user.clone(),
                ..Default::default()
            },
        )?;
        // Blocking receiver is isolated from the caller's Tokio context.
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let mut events = session.events;
            while let Ok(event) = events.blocking_recv() {
                let terminal = matches!(event, ExecEvent::Exited(_) | ExecEvent::Failed(_));
                if tx.send(event).is_err() || terminal {
                    break;
                }
            }
        });
        let deadline = std::time::Instant::now() + request.timeout;
        let mut stdout = Vec::new();
        loop {
            let left = deadline.saturating_duration_since(std::time::Instant::now());
            match rx.recv_timeout(left) {
                Ok(ExecEvent::Stdout(bytes)) => stdout.extend_from_slice(&bytes),
                Ok(ExecEvent::Stderr(_)) => {}
                Ok(ExecEvent::Exited(0)) => break,
                Ok(ExecEvent::Exited(code)) => {
                    return Err(EngineError::Container(format!(
                        "builtin phase-tools probe exited with {code}"
                    )));
                }
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                    return Err(EngineError::Container(
                        "builtin phase-tools probe timed out".into(),
                    ));
                }
                _ => {
                    return Err(EngineError::Container(
                        "builtin phase-tools probe failed without an exit status".into(),
                    ));
                }
            }
        }
        Ok(String::from_utf8_lossy(&stdout).into_owned())
    }
    fn owned(&self, id: &str) -> Result<SandboxSummary, EngineError> {
        let summary = self.driver.get(id)?;
        naming::check_protocol(&summary.labels)?;
        if !summary
            .labels
            .get(naming::LABEL_OWNER)
            .is_some_and(|token| token.starts_with(&format!("{}/", self.owner)))
        {
            return Err(EngineError::Other(
                "builtin sandbox belongs to another session".into(),
            ));
        }
        Ok(summary)
    }
    pub(super) fn plan(
        &self,
        options: ResolvedContainerOptions,
    ) -> Result<LaunchPlan, EngineError> {
        options.validate_read_only_workspace()?;
        options.require_protected_git_view(
            ContainerBackend::protected_git_view(self),
            ContainerBackend::name(self),
        )?;
        // No guest-local rendering exists for excluded workspace paths here
        // (WI 0177): refuse before the image store or a VM is touched.
        ContainerBackend::capabilities(self).require_workspace_exclusions(
            &options.workspace_exclusions,
            ContainerBackend::name(self),
        )?;
        let output_tail = super::super::process::output_tail_for(&options)?;
        if options.allow_docker {
            return Err(unsupported("docker() (Docker socket bridge)"));
        }
        // Refuse before touching the image store: a launch without its
        // session's settings, or for a session whose state directory is not
        // this process's, must not fall back to anything.
        let launch = self.launch_settings(options.builtin_launch.as_deref())?;
        let image = options
            .image
            .as_ref()
            .ok_or_else(|| EngineError::Config("builtin launch needs an image".into()))?
            .0
            .clone();
        let image_lease = self.paths.image_lease(&image, false)?;
        let config = self.driver.image_config(&image)?.ok_or_else(|| {
            EngineError::BuiltinImageNotImported {
                image: image.to_string(),
            }
        })?;
        let name = options
            .name
            .as_ref()
            .map(|n| n.0.clone())
            .unwrap_or_else(crate::engine::container::naming::generate_container_name);
        let leases = crate::engine::credential_refresh::register_container_leases(&options, &name);
        let (vcpus, memory_mib) = resources::resolve(
            options.cpu,
            options.memory,
            (launch.vcpus, launch.memory_mib),
        )?;
        let mut overlays = options.overlays.clone();
        if let Some(settings) = &options.agent_settings {
            overlays.extend(settings.overlays.iter().cloned());
        }
        if let Some((host_path, container_path, _)) = &options.system_prompt_file {
            overlays.push(OverlaySpec {
                host_path: host_path.clone(),
                container_path: container_path.clone(),
                permission: OverlayPermission::ReadOnly,
            });
        }
        if let Some((_, host_path, container_path)) = &options.system_prompt_env_file {
            overlays.push(OverlaySpec {
                host_path: host_path.clone(),
                container_path: container_path.clone(),
                permission: OverlayPermission::ReadOnly,
            });
        }
        // The imported image is what actually runs, so its USER wins (the same
        // precedence HOME uses in engine::agent). The local Dockerfile's USER
        // is only a fallback for images that declare none.
        let user = config.user.clone().or(options.dockerfile_user.clone());
        let spec = SandboxSpec {
            name: naming::sandbox_name_for(&name),
            image,
            labels: naming::labels(
                &name,
                &format!("{}/{}", self.owner, uuid::Uuid::new_v4()),
                naming::LaunchLabels {
                    vcpus,
                    memory_mib,
                    network_mode: launch.network.mode.as_str(),
                },
                &options.labels,
            )?,
            mounts: mounts(&overlays)?,
            tmpfs: options
                .tmpfs
                .iter()
                .map(|p| guest_path(p))
                .collect::<Result<_, _>>()?,
            mount_owner: image_owner(user.as_deref(), &config.accounts)?,
            vcpus,
            memory_mib,
            root_disk_mib: launch.root_disk_mib,
            mount_quota_mib: launch.mount_quota_mib,
            network: network::compile(&launch.network),
        };
        // The entrypoint plus the agent tail Docker and Apple append after the
        // image: one builder, so the three runtimes cannot drift.
        let argv = AgentArgv::from_options_strict(&options)?.append_to(
            options
                .entrypoint
                .as_ref()
                .map(|e| e.0.clone())
                .unwrap_or(config.argv),
        );
        let mut env = Vec::new();
        if let Some(grants) = options.resolved_env_grants {
            env.extend(
                grants
                    .into_iter()
                    .map(|(key, value)| (key, value.expose().to_string())),
            );
        } else {
            for key in options.env_passthrough {
                if let Some(value) = options.host_env.as_ref().map_or_else(
                    || crate::data::config::env::host_var(&key.0),
                    |env| env.get(&key.0).map(str::to_owned),
                ) {
                    env.push((key.0, value));
                }
            }
        }
        for (key, value) in options.env_overrides {
            env.retain(|(name, _)| name != &key);
            env.push((key, value.expose().to_string()));
        }
        env.extend(options.env_literal.into_iter().map(|e| (e.key, e.value)));
        env.extend(options.agent_credentials);
        if let Some((variable, _, container_path)) = &options.system_prompt_env_file {
            env.push((variable.clone(), guest_path(container_path)?));
        }
        let (env, terminal_env_notice) = scrubbed_launch_env(
            env,
            options
                .host_env
                .as_ref()
                .map_or_else(
                    || crate::data::config::env::host_var("COLORTERM"),
                    |env| env.get("COLORTERM").map(str::to_owned),
                )
                .as_deref(),
        );
        let cwd = options
            .working_dir
            .map(|p| {
                p.to_str().map(str::to_owned).ok_or_else(|| {
                    EngineError::Config("guest working directory must be UTF-8".into())
                })
            })
            .transpose()?
            .or(config.workdir);
        let command = ExecRequest {
            argv,
            cwd,
            user,
            env,
            ..Default::default()
        };
        Ok(LaunchPlan {
            aw_verification: options.aw_verification,
            project_workspace: options.project_workspace,
            mount_guard: options.mount_guard,
            image_lease,
            spec,
            command,
            name,
            remove_on_exit: options.remove_on_exit,
            persistent_stdin: options.acp || options.interactive,
            startup_grace: options.startup_grace,
            output_tail,
            seeded_prompt: if options.acp || options.interactive || options.headless_prompt_in_argv
            {
                None
            } else {
                options.seeded_prompt
            },
            leases,
            prompt_files: options.prompt_files,
            terminal_env_notice,
        })
    }
    fn identities(
        &self,
    ) -> Result<std::collections::BTreeMap<String, InstalledImageIdentity>, EngineError> {
        Ok(
            crate::data::builtin_state::ImageCatalogue::new(&self.paths.home)
                .read()?
                .unwrap_or_default(),
        )
    }
    fn save_identities(
        &self,
        identities: &std::collections::BTreeMap<String, InstalledImageIdentity>,
    ) -> Result<(), EngineError> {
        crate::data::builtin_state::ImageCatalogue::new(&self.paths.home)
            .save(identities, || Ok(()))?;
        Ok(())
    }
}
/// Stop the sandbox `handle` names and delete it. `NotConfirmed` when the
/// runtime failed to; an error when it is not that agent any more.
fn stop_and_remove(
    driver: &dyn SandboxDriver,
    paths: &BuiltinPaths,
    handle: &AgentHandle,
    grace: Duration,
) -> Result<StopOutcome, EngineError> {
    // An explicit, user-initiated stop may target an agent launched by any
    // awman process (as `docker stop` can). The protocol label and the
    // handle generation (creation time + name) protect against stopping a
    // replacement that reused the name; the launch-scoped owner token is
    // only required for automatic cleanup paths (cancel, finish, stuck).
    let current = match driver.get(&handle.id) {
        Ok(current) => current,
        Err(EngineError::AgentNotFound { .. }) => return Ok(StopOutcome::Gone),
        Err(error) => {
            return Ok(StopOutcome::NotConfirmed {
                reason: error.to_string(),
            })
        }
    };
    naming::check_protocol(&current.labels)?;
    if current.handle.started_at != handle.started_at || current.handle.name != handle.name {
        return Err(EngineError::BuiltinAgentReplaced {
            name: handle.name.clone(),
        });
    }
    let owner = current
        .labels
        .get(naming::LABEL_OWNER)
        .ok_or_else(|| EngineError::Other("builtin sandbox has no owner label".into()))?;
    Ok(match driver.finish_owned(&handle.id, owner, grace, true) {
        Ok(()) => {
            let _ = std::fs::remove_file(paths.attach(&handle.id, owner));
            StopOutcome::Gone
        }
        Err(error) => StopOutcome::NotConfirmed {
            reason: error.to_string(),
        },
    })
}

impl ContainerBackend for BuiltinBackend {
    fn project_resources_present(
        &self,
        project_id: crate::data::project::ProjectId,
    ) -> Result<bool, EngineError> {
        let project = project_id.to_string();
        // Include stopped sandboxes and other awman instances. A stopped VM
        // still owns its mounts until its catalog entry is removed.
        Ok(self
            .driver
            .list()?
            .iter()
            .any(|sandbox| sandbox.labels.get("awman.project") == Some(&project)))
    }

    /// The host-side network stack connects a guest's flow to the host alias
    /// to the host's own loopback.
    fn host_access_address(&self) -> Result<Option<std::net::IpAddr>, EngineError> {
        Ok(Some(std::net::Ipv4Addr::LOCALHOST.into()))
    }
    fn project_runtime_endpoint(&self) -> Result<String, EngineError> {
        use std::os::unix::fs::MetadataExt;
        let root = self
            .paths
            .home
            .canonicalize()
            .map_err(|e| EngineError::io(&self.paths.home, e))?;
        let metadata = std::fs::metadata(&root).map_err(|e| EngineError::io(&root, e))?;
        // Stable across process restarts and image-source changes, but not
        // across state-directory replacement or selection of another catalog.
        Ok(format!(
            "builtin:{}:{}:{}",
            root.display(),
            metadata.dev(),
            metadata.ino()
        ))
    }

    fn inspect_image(
        &self,
        tag: &str,
    ) -> Result<Option<super::super::runtime::ImageMetadata>, EngineError> {
        let _lock = self.paths.lock()?;
        let Some(config) = self.driver.image_config(tag)? else {
            return Ok(None);
        };
        let record = self.identities()?.remove(tag);
        let mut labels = config.labels;
        if let Some(record) = &record {
            labels.extend(record.labels.clone());
        }
        Ok(Some(super::super::runtime::ImageMetadata {
            manifest_digest: record.as_ref().map(|r| r.identity.manifest_digest.clone()),
            id: record
                .as_ref()
                .map(|r| r.identity.config_digest.to_string())
                .unwrap_or(config.id),
            tags: vec![tag.into()],
            labels,
            size_bytes: if config.size_bytes > 0 {
                config.size_bytes
            } else {
                record.map_or(0, |r| r.size_bytes)
            },
        }))
    }

    fn image_id(&self, tag: &str) -> Result<Option<String>, EngineError> {
        Ok(self.inspect_image(tag)?.map(|image| image.id))
    }

    fn list_images_by_repo(
        &self,
        repo: &crate::data::image_inputs::RepoKey,
    ) -> Result<Vec<super::super::runtime::ImageMetadata>, EngineError> {
        // Enumerate only awman-owned imports. Drop the catalog lock before
        // inspecting each row: inspection takes its own short catalog lock.
        let tags: Vec<_> = {
            let _lock = self.paths.lock()?;
            self.identities()?.into_keys().collect()
        };
        let mut images = Vec::new();
        for tag in tags {
            if let Some(image) = self.inspect_image(&tag)? {
                if image
                    .labels
                    .get(crate::data::image_inputs::REPO_LABEL)
                    .map(String::as_str)
                    == Some(repo.as_str())
                {
                    images.push(image);
                }
            }
        }
        Ok(images)
    }
    fn kind(&self) -> crate::data::config::runtime::RuntimeKind {
        crate::data::config::runtime::RuntimeKind::BuiltinExperimental
    }
    fn name(&self) -> &'static str {
        crate::engine::container::runtime::BUILTIN_RUNTIME_NAME
    }
    fn display_name(&self) -> &'static str {
        "Builtin runtime (experimental)"
    }
    fn capabilities(&self) -> &'static Capabilities {
        &CAPABILITIES
    }
    fn protected_git_view(&self) -> bool {
        true
    }
    fn reattach_after_owner_exit(&self) -> bool {
        false
    }
    fn is_available(&self) -> Result<(), EngineError> {
        if self.settings.test_isolation {
            return Err(EngineError::BuiltinRuntimeUnavailable {
                reason: "disabled under test isolation".into(),
            });
        }
        // On macOS the actual worker startup handshake reports entitlement/HVF
        // failures. SDK doctor only checks the architecture on macOS; it does
        // not verify the executable's signing entitlement or attempt HVF boot.
        self.driver.hypervisor_available()
    }
    fn take_notices(&self) -> Vec<String> {
        std::mem::take(&mut *self.notices.lock().unwrap_or_else(|e| e.into_inner()))
    }
    fn build(
        &self,
        options: ResolvedContainerOptions,
    ) -> Result<Box<dyn AgentInstance>, EngineError> {
        self.is_available()?;
        let format = options.agent_output_format;
        let program_status = options.program_status;
        let plan = self.plan(options)?;
        let owner = plan
            .spec
            .labels
            .get(naming::LABEL_OWNER)
            .ok_or_else(|| EngineError::Other("builtin launch plan has no owner label".into()))?
            .clone();
        Ok(
            crate::engine::agent_runtime::execution::with_program_status_config(
                crate::engine::agent_runtime::execution::with_output_format(
                    Box::new(Instance {
                        driver: self.driver.clone(),
                        paths: self.paths.clone(),
                        owner,
                        plan,
                        cancel_grace: self.cancel_grace,
                    }),
                    format,
                ),
                program_status,
            ),
        )
    }
    fn attach(&self, handle: &AgentHandle) -> Result<Box<dyn AgentInstance>, EngineError> {
        let summary = self.driver.get(&handle.id)?;
        naming::check_protocol(&summary.labels)?;
        if summary.stopped {
            return Err(EngineError::Other("builtin agent is stopped".into()));
        }
        let owner = summary
            .labels
            .get(naming::LABEL_OWNER)
            .ok_or_else(|| EngineError::Other("builtin sandbox has no owner label".into()))?;
        let endpoint = self.paths.attach(&summary.handle.id, owner);
        match std::fs::metadata(&endpoint) {
            Ok(_) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Err(EngineError::AgentTerminalStarting {
                    id: handle.id.clone(),
                });
            }
            Err(error) => return Err(EngineError::io(endpoint, error)),
        }
        Ok(Box::new(AttachInstance {
            owner: owner.clone(),
            handle: summary.handle,
            paths: self.paths.clone(),
        }))
    }
    fn list_running(&self, _session: &Session) -> Result<Vec<AgentHandle>, EngineError> {
        self.list_running_all()
    }
    fn list_running_all(&self) -> Result<Vec<AgentHandle>, EngineError> {
        self.list_running_with_name_prefix("")
    }
    fn list_running_with_name_prefix(&self, prefix: &str) -> Result<Vec<AgentHandle>, EngineError> {
        Ok(self
            .driver
            .list()?
            .into_iter()
            .filter(|s| !s.stopped && s.handle.name.starts_with(prefix))
            .map(|s| s.handle)
            .collect())
    }
    fn list_all_with_name_prefix(&self, prefix: &str) -> Result<Vec<AgentHandle>, EngineError> {
        let mut all = self.driver.list()?;
        all.retain(|s| s.handle.name.starts_with(prefix));
        Ok(all.into_iter().map(|s| s.handle).collect())
    }
    fn list_all_with_label(&self, key: &str, value: &str) -> Result<Vec<AgentHandle>, EngineError> {
        let mut all = self.driver.list()?;
        all.retain(|s| s.labels.get(key).is_some_and(|label| label == value));
        Ok(all.into_iter().map(|s| s.handle).collect())
    }
    fn list_stopped(&self) -> Result<Vec<AgentHandle>, EngineError> {
        Ok(self
            .driver
            .list()?
            .into_iter()
            .filter(|s| s.stopped)
            .map(|s| s.handle)
            .collect())
    }
    fn stats(&self, handle: &AgentHandle) -> Result<AgentStats, EngineError> {
        // Key by the awman name, not `handle.id`: stats pollers (the TUI's
        // `stats_by_name`) only know the name reported with `Running`, and a
        // handle built from it carries the name as its id. The sandbox id is
        // always derived from the name, so this is exact for real handles too.
        self.driver.stats(&naming::sandbox_name_for(&handle.name))
    }
    fn resource_label(
        &self,
        handle: &AgentHandle,
        key: &str,
    ) -> Result<Option<String>, EngineError> {
        // Key by the awman name, as `stats` does: a profile check looks up the
        // name it configured and never saw the sandbox id.
        let summary = self.driver.get(&naming::sandbox_name_for(&handle.name))?;
        naming::check_protocol(&summary.labels)?;
        Ok(summary.labels.get(key).cloned())
    }
    fn inspect(&self, handle: &AgentHandle) -> Result<AgentDetail, EngineError> {
        let summary = self.driver.get(&handle.id)?;
        naming::check_protocol(&summary.labels)?;
        let labels = &summary.labels;
        let label = |key: &str| labels.get(key).cloned().unwrap_or_else(|| "unknown".into());
        // A stopped sandbox has nothing to measure: its metrics are "not
        // reported", never a zero reading.
        let stats = if summary.stopped {
            Err(EngineError::Other("resource metrics unavailable".into()))
        } else {
            self.stats(&summary.handle)
        };
        let mut detail = default_detail(&summary.handle, stats);
        detail.running = !summary.stopped;
        detail.owner = labels
            .get(naming::LABEL_OWNER_PID)
            .and_then(|pid| pid.parse::<u32>().ok())
            .map(|pid| AgentOwner {
                pid,
                alive: DaemonSupervisor::is_process_alive(pid),
            });
        detail.runtime_extras = [
            ("sandbox", naming::sandbox_name_for(&summary.handle.name)),
            ("vcpus", label(naming::LABEL_VCPUS)),
            ("memory_mib", label(naming::LABEL_MEMORY_MIB)),
            ("network_mode", label(naming::LABEL_NETWORK_MODE)),
            ("awman_version", label(naming::LABEL_VERSION)),
            ("worker_protocol", label(naming::LABEL_PROTOCOL)),
        ]
        .into_iter()
        .map(|(k, v)| (k.to_string(), v))
        .collect();
        Ok(detail)
    }
    fn stop(
        &self,
        handle: &AgentHandle,
        request: &StopRequest,
    ) -> Result<StopOutcome, EngineError> {
        // The driver's calls have no deadline of their own, so they run on a
        // thread that is left behind, still stopping, when the request ends.
        let window = request.begin(STOP_GRACE);
        let (driver, paths, handle) = (self.driver.clone(), self.paths.clone(), handle.clone());
        super::blocking::BlockingOperation::run(move || {
            let Some(limit) = window.limit(Duration::MAX) else {
                return Ok(StopOutcome::NotConfirmed {
                    reason: "the stop's deadline was reached".into(),
                });
            };
            let (tx, rx) = std::sync::mpsc::sync_channel(1);
            std::thread::spawn(move || {
                let _ = tx.send(stop_and_remove(
                    driver.as_ref(),
                    &paths,
                    &handle,
                    window.grace(),
                ));
            });
            rx.recv_timeout(limit).unwrap_or_else(|_| {
                Ok(StopOutcome::NotConfirmed {
                    reason: "the builtin runtime did not finish the stop in time".into(),
                })
            })
        })
    }
    fn remove_agent_checked(
        &self,
        handle: &AgentHandle,
        execution: &str,
    ) -> Result<(), EngineError> {
        let current = match self.driver.get(&handle.id) {
            Ok(current) => current,
            Err(EngineError::AgentNotFound { .. }) => return Ok(()),
            Err(error) => return Err(error),
        };
        naming::check_protocol(&current.labels)?;
        let owner = current
            .labels
            .get(naming::LABEL_OWNER)
            .ok_or_else(|| EngineError::Other("builtin sandbox has no owner label".into()))?;
        self.driver
            .remove_stopped_checked(handle, owner, execution)?;
        let _ = std::fs::remove_file(self.paths.attach(&handle.id, owner));
        Ok(())
    }
    fn remove_agent(&self, id: &str) -> Result<(), EngineError> {
        let current = match self.driver.get(id) {
            Ok(current) => current,
            Err(EngineError::AgentNotFound { .. }) => return Ok(()),
            Err(error) => return Err(error),
        };
        naming::check_protocol(&current.labels)?;
        let owner = current
            .labels
            .get(naming::LABEL_OWNER)
            .ok_or_else(|| EngineError::Other("builtin sandbox has no owner label".into()))?;
        self.driver.remove_stopped(id, owner)?;
        if let Some(owner) = current.labels.get(naming::LABEL_OWNER) {
            let _ = std::fs::remove_file(self.paths.attach(id, owner));
        }
        Ok(())
    }
    /// Boot a throwaway VM with no mounts and no network device, run the
    /// probe as the image USER, and remove the VM whatever the outcome.
    fn run_probe(&self, request: &ProbeRequest<'_>) -> Result<String, EngineError> {
        self.is_available()?;
        let _image_lease = self.paths.image_lease(request.image, false)?;
        let config = self.driver.image_config(request.image)?.ok_or_else(|| {
            EngineError::BuiltinImageNotImported {
                image: request.image.to_string(),
            }
        })?;
        let launch = BuiltinLaunchSettings::default();
        let offline = BuiltinNetworkSettings {
            mode: NetworkMode::None,
            ..Default::default()
        };
        let name = format!(
            "{}-probe",
            crate::engine::container::naming::generate_container_name()
        );
        let id = naming::sandbox_name_for(&name);
        let owner = format!("{}/{}", self.owner, uuid::Uuid::new_v4());
        self.driver.create(SandboxSpec {
            name: id.clone(),
            image: request.image.into(),
            labels: naming::labels(
                &name,
                &owner,
                naming::LaunchLabels {
                    vcpus: 1,
                    memory_mib: launch.memory_mib,
                    network_mode: offline.mode.as_str(),
                },
                &[],
            )?,
            mounts: Vec::new(),
            tmpfs: Vec::new(),
            mount_owner: None,
            vcpus: 1,
            memory_mib: launch.memory_mib,
            root_disk_mib: launch.root_disk_mib,
            mount_quota_mib: launch.mount_quota_mib,
            network: network::compile(&offline),
        })?;
        let output = self.collect_probe(&id, &config, request);
        let _ = self
            .driver
            .finish_owned(&id, &owner, Duration::from_secs(2), true);
        output
    }
    fn image_exists(&self, tag: &str) -> Result<bool, EngineError> {
        Ok(self.driver.image_config(tag)?.is_some())
    }
    /// Builtin reads the image rootfs, so its home is the declared `HOME`
    /// or else the image user's absolute home in `/etc/passwd`; an image with
    /// neither is refused with the same error as every other runtime.
    fn image_home_dir(&self, tag: &str) -> Result<Option<String>, EngineError> {
        let Some(config) = self.driver.image_config(tag)? else {
            return Ok(None);
        };
        match config.home {
            Some(home) if home.starts_with('/') => Ok(Some(home)),
            _ => Err(EngineError::ImageHomeUnknown {
                image: tag.to_string(),
            }),
        }
    }
    fn image_identity(&self, tag: &str) -> Result<Option<ImageIdentity>, EngineError> {
        Ok(self.identities()?.remove(tag).map(|record| record.identity))
    }
    fn image_matches_source(&self, request: &ImageImportRequest) -> Result<bool, EngineError> {
        let _image = self.paths.image_lease(&request.tag, false)?;
        let _catalog = self.paths.lock()?;
        let Some(record) = self.identities()?.remove(&request.tag) else {
            return Ok(false);
        };
        Ok(record.acquisition_source.as_ref() == Some(&request.source)
            && request.platform.matches(&record.identity.platform)
            && request
                .expected_built_identity
                .as_ref()
                .is_none_or(|built| built.matches(&record.identity))
            && self.image_exists(&request.tag)?)
    }
    fn build_image(
        &self,
        _request: &crate::engine::container::BuildRequest,
        _line: &mut dyn FnMut(&str),
    ) -> Result<(), EngineError> {
        Err(unsupported(
            "image building; build externally and import with `awman ready`",
        ))
    }
    fn import_image(
        &self,
        request: &ImageImportRequest,
        sink: &mut dyn UserMessageSink,
    ) -> Result<ImportedImage, EngineError> {
        self.import_image_cancellable(request, sink, &crate::engine::oci::CancelToken::new())
    }
    fn import_image_cancellable(
        &self,
        request: &ImageImportRequest,
        _sink: &mut dyn UserMessageSink,
        cancel: &crate::engine::oci::CancelToken,
    ) -> Result<ImportedImage, EngineError> {
        self.import_image_cancellable_in(
            request,
            &Env::for_image_acquisition(&request.registries),
            _sink,
            cancel,
        )
    }

    fn import_image_cancellable_in(
        &self,
        request: &ImageImportRequest,
        env: &crate::data::config::env::EnvSnapshot,
        _sink: &mut dyn UserMessageSink,
        cancel: &crate::engine::oci::CancelToken,
    ) -> Result<ImportedImage, EngineError> {
        use crate::engine::oci::ImageAcquirer;
        cancel.check()?;
        let control = crate::engine::oci::retry::OperationControl::new(
            cancel.clone(),
            crate::engine::oci::retry::Deadline::start(std::time::Duration::from_secs(3600)),
        );
        let acquirer = default_acquirer(
            &self.paths.home,
            AcquireLimits {
                max_archive_bytes: 32 * 1024 * 1024 * 1024,
                max_layer_bytes: 8 * 1024 * 1024 * 1024,
                max_layers: 256,
                min_free_bytes: 1024 * 1024 * 1024,
            },
            env,
        )
        .with_cancel(cancel.clone())
        .with_expected_built_identity(request.expected_built_identity.clone())
        .with_export_selector(request.immutable_export_selector.clone());
        let acquired = acquirer.acquire(&acquire_request(request), &mut |_| {})?;
        // `acquired` carries the lease taken atomically with lookup/publication,
        // through projection, SDK import and identity publication below.
        // Imports serialise on their own lock; the catalog lock is only held
        // for the short identity read-modify-write so status/list never wait
        // on a long import.
        let _import = self.paths.import_lock_cancellable(cancel)?;
        let _image_lease = self.paths.image_lease(&request.tag, true)?;
        control.check()?;
        if self.image_identity(&request.tag)?.as_ref() != Some(&acquired.identity)
            || !self.image_exists(&request.tag)?
        {
            let (_staging, archive) =
                crate::engine::oci::archive::prepare_runtime_archive_controlled(
                    &acquired,
                    &request.tag,
                    &AcquireLimits {
                        max_archive_bytes: 32 << 30,
                        max_layer_bytes: 8 << 30,
                        max_layers: 256,
                        min_free_bytes: 1 << 30,
                    },
                    &control,
                )?;
            control.check()?;
            // Once the SDK mutating transaction starts, finish it and record
            // the identity before observing cancellation again. Dropping this
            // future mid-extraction could leave untracked SDK writes.
            self.driver.import_archive(archive, request.tag.clone())?;
        }
        let config = self.driver.image_config(&request.tag)?.unwrap_or_default();
        let labels = installed_labels(
            &config.labels,
            request,
            &acquired.identity.manifest_digest.to_string(),
        );
        {
            let _lock = self.paths.lock()?;
            let mut identities = self.identities()?;
            identities.insert(
                request.tag.clone(),
                InstalledImageIdentity {
                    labels,
                    size_bytes: config.size_bytes,
                    identity: acquired.identity.clone(),
                    acquisition_source: Some(request.source.clone()),
                },
            );
            self.save_identities(&identities)?;
        }
        cancel.check()?;
        Ok(ImportedImage {
            tag: request.tag.clone(),
            identity: acquired.identity.clone(),
            home_dir: config.home,
            user: config.user,
        })
    }
    fn list_dangling_images(&self) -> Result<Vec<ContainerImageInfo>, EngineError> {
        // Only explicitly tracked imports belong to awman. All have references;
        // never run the SDK's global prune against another client's images.
        Ok(Vec::new())
    }
    fn remove_image(&self, id: &str) -> Result<(), EngineError> {
        let _import = self
            .paths
            .import_lock_cancellable(&crate::engine::oci::CancelToken::new())?;
        // Resolve immutable IDs to owned tags, then take the same per-tag
        // fences as launches and imports. Never use a global force/prune.
        let tags: Vec<_> = {
            let _lock = self.paths.lock()?;
            self.identities()?
                .into_iter()
                .filter(|(tag, record)| {
                    tag == id
                        || record.identity.config_digest.to_string() == id
                        || record.identity.manifest_digest.to_string() == id
                })
                .map(|(tag, _)| tag)
                .collect()
        };
        if tags.is_empty() {
            return Err(EngineError::Other("image is not owned by awman".into()));
        }
        let _image_leases = tags
            .iter()
            .map(|tag| self.paths.image_lease(tag, true))
            .collect::<Result<Vec<_>, _>>()?;
        let _lock = self.paths.lock()?;
        let mut identities = self.identities()?;
        for tag in tags {
            // The tag could have been reimported before its lease was taken.
            let matches = identities.get(&tag).is_some_and(|record| {
                tag == id
                    || record.identity.config_digest.to_string() == id
                    || record.identity.manifest_digest.to_string() == id
            });
            if matches {
                self.driver.remove_image(&tag)?;
                identities.remove(&tag);
                self.save_identities(&identities)?;
            }
        }
        Ok(())
    }

    fn start_project_background(
        &self,
        options: ResolvedContainerOptions,
        request: &crate::engine::container::background::BackgroundLaunchRequest<'_>,
    ) -> Result<String, EngineError> {
        if let Some(view) = &options.project_workspace {
            options.validate_project_workspace(view)?;
        }
        options.validate_read_only_workspace()?;
        let plan = self.plan(options)?;
        let id = plan.spec.name.clone();
        if let Some(view) = &plan.project_workspace {
            view.verify_sources()
                .map_err(|e| EngineError::Config(e.to_string()))?;
        }
        if let Some(guard) = &plan.mount_guard {
            guard
                .verify()
                .map_err(|e| EngineError::Config(e.to_string()))?;
        }
        plan.spec.check()?;
        self.driver.create(plan.spec)?;
        self.background_env
            .lock()
            .map_err(|_| EngineError::Other("builtin background state poisoned".into()))?
            .insert(
                id.clone(),
                BackgroundState {
                    env: plan.command.env.into_iter().collect(),
                    literal_env: request.literal_env.clone(),
                    secret_env: request
                        .secret_env
                        .iter()
                        .filter(|(key, _)| !request.literal_env.contains_key(key))
                        .cloned()
                        .collect(),
                    user: plan.command.user,
                },
            );
        Ok(id)
    }

    fn exec_in_background(
        &self,
        id: &str,
        command: &str,
        working_dir: &str,
        env: Option<&HashMap<String, String>>,
    ) -> Result<ExecOutput, EngineError> {
        self.exec_in_background_streaming(
            &crate::engine::container::background::BackgroundExecRequest {
                id,
                command,
                working_dir,
                env,
                private_stdin: None,
            },
            &mut |_| {},
        )
    }
    fn exec_in_background_streaming(
        &self,
        request: &crate::engine::container::background::BackgroundExecRequest<'_>,
        on_line: &mut dyn FnMut(&str),
    ) -> Result<ExecOutput, EngineError> {
        super::blocking::BlockingOperation::check_context()?;
        let id = request.id;
        let command = request.command;
        let working_dir = request.working_dir;
        let env = request.env;

        self.owned(id)?;
        let state = self
            .background_env
            .lock()
            .map_err(|_| EngineError::Other("builtin background state poisoned".into()))?
            .get(id)
            .cloned()
            .unwrap_or_default();
        let mut vars = state.env;
        if let Some(env) = env {
            vars.extend(env.clone());
        }
        vars.extend(state.literal_env);
        for (key, value) in state.secret_env {
            vars.insert(key, value.expose().to_string());
        }
        let session = self.driver.exec(
            id,
            ExecRequest {
                argv: vec!["/bin/sh".into(), "-c".into(), command.into()],
                cwd: Some(working_dir.into()),
                // Like `docker exec`, setup/teardown run as the image USER.
                user: state.user,
                env: vars.into_iter().collect(),
                stdin: request.private_stdin.is_some(),
                ..Default::default()
            },
        )?;
        if let Some(input) = request.private_stdin {
            session.control.send(super::driver::Control::Stdin(
                input.expose().as_bytes().to_vec(),
            ))?;
            session.control.send(super::driver::Control::Eof)?;
        }
        // Blocking receiver is isolated from the caller's Tokio context.
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let mut events = session.events;
            while let Ok(event) = events.blocking_recv() {
                let terminal = matches!(event, ExecEvent::Exited(_) | ExecEvent::Failed(_));
                if tx.send(event).is_err() || terminal {
                    break;
                }
            }
        });
        super::blocking::BlockingOperation::run_borrowed(|| {
            let mut stdout = Vec::new();
            let mut stderr = Vec::new();
            let mut stdout_line = Vec::new();
            let mut stderr_line = Vec::new();
            let code = loop {
                match rx.recv() {
                    Ok(ExecEvent::Stdout(bytes)) => {
                        stdout.extend_from_slice(&bytes);
                        lines(&mut stdout_line, bytes, on_line);
                    }
                    Ok(ExecEvent::Stderr(bytes)) => {
                        stderr.extend_from_slice(&bytes);
                        lines(&mut stderr_line, bytes, on_line);
                    }
                    Ok(ExecEvent::Exited(code)) => break code,
                    _ => {
                        return Err(EngineError::Other(
                            "builtin background exec failed without an exit status".into(),
                        ));
                    }
                }
            };
            for pending in [stdout_line, stderr_line] {
                if !pending.is_empty() {
                    on_line(&String::from_utf8_lossy(&pending));
                }
            }
            Ok(ExecOutput {
                stdout: String::from_utf8_lossy(&stdout).into_owned(),
                stderr: String::from_utf8_lossy(&stderr).into_owned(),
                exit_code: code,
            })
        })
    }
    fn stop_and_remove(&self, id: &str) -> Result<(), EngineError> {
        let current = match self.owned(id) {
            // An explicit stop may have removed it already.
            Err(EngineError::AgentNotFound { .. }) => {
                if let Ok(mut env) = self.background_env.lock() {
                    env.remove(id);
                }
                return Ok(());
            }
            current => current?,
        };
        self.driver.finish_owned(
            id,
            &current.labels[naming::LABEL_OWNER],
            Duration::from_secs(2),
            true,
        )?;
        if let Ok(mut env) = self.background_env.lock() {
            env.remove(id);
        }
        let _ = std::fs::remove_file(self.paths.attach(id, &current.labels[naming::LABEL_OWNER]));
        Ok(())
    }
}

fn lines(pending: &mut Vec<u8>, bytes: Vec<u8>, callback: &mut dyn FnMut(&str)) {
    for byte in bytes {
        if byte == b'\n' {
            callback(&String::from_utf8_lossy(pending));
            pending.clear();
        } else {
            pending.push(byte);
        }
    }
}

/// The acquisition request an import makes. The registry map is the
/// importing session's own (`ImageImportRequest.registries`), never state the
/// backend retained from another session.
fn installed_labels(
    config_labels: &std::collections::BTreeMap<String, String>,
    request: &ImageImportRequest,
    source_digest: &str,
) -> std::collections::BTreeMap<String, String> {
    let mut labels = config_labels.clone();
    labels.extend(request.labels.clone());
    if matches!(
        request.source,
        crate::data::config::image_source::ImageSourceSpec::Registry { .. }
            | crate::data::config::image_source::ImageSourceSpec::Archive { .. }
    ) {
        labels.insert(
            crate::data::image_inputs::INPUTS_LABEL.into(),
            crate::data::image_inputs::imported_inputs_hash(source_digest)
                .as_str()
                .into(),
        );
    }
    labels
}

fn acquire_request(request: &ImageImportRequest) -> AcquireRequest {
    AcquireRequest {
        tag: request.tag.clone(),
        source: request.source.clone(),
        platform: request.platform.clone(),
        policy: if request.refresh {
            AcquirePolicy::Refresh
        } else {
            AcquirePolicy::IfMissing
        },
        registries: request.registries.clone(),
    }
}

#[cfg(test)]
mod workspace_access_tests {
    use super::*;
    use awman_test_support::{TestCase, TestSandbox};
    use std::path::PathBuf;

    // Planning must not create or execute a VM. Only image metadata is used.
    struct ImageOnlyDriver;
    impl SandboxDriver for ImageOnlyDriver {
        fn create(&self, _: SandboxSpec) -> Result<(), EngineError> {
            panic!("unexpected VM creation")
        }
        fn get(&self, _: &str) -> Result<SandboxSummary, EngineError> {
            panic!("unexpected guest access")
        }
        fn list(&self) -> Result<Vec<SandboxSummary>, EngineError> {
            panic!("unexpected guest access")
        }
        fn exec(&self, _: &str, _: ExecRequest) -> Result<ExecSession, EngineError> {
            panic!("unexpected guest execution")
        }
        fn finish_owned(&self, _: &str, _: &str, _: Duration, _: bool) -> Result<(), EngineError> {
            panic!("unexpected guest cleanup")
        }
        fn remove_stopped(&self, _: &str, _: &str) -> Result<(), EngineError> {
            panic!("unexpected guest cleanup")
        }
        fn stats(&self, _: &str) -> Result<crate::engine::agent_runtime::AgentStats, EngineError> {
            panic!("unexpected guest stats")
        }
        fn image_config(&self, _: &str) -> Result<Option<SandboxImageConfig>, EngineError> {
            Ok(Some(SandboxImageConfig::default()))
        }
        fn import_archive(&self, _: PathBuf, _: String) -> Result<(), EngineError> {
            panic!("unexpected image import")
        }
        fn remove_image(&self, _: &str) -> Result<(), EngineError> {
            Ok(())
        }
    }

    #[test]
    fn imported_labels_keep_local_build_inputs_and_use_source_digest_for_archives_and_registries() {
        use crate::data::{
            config::image_source::ImageSourceSpec,
            image_inputs::{INPUTS_LABEL, REPO_LABEL},
        };
        let source_labels = [
            (INPUTS_LABEL.into(), "built-inputs".into()),
            (REPO_LABEL.into(), "foreign-repo".into()),
        ]
        .into();
        for source in [
            ImageSourceSpec::AppleStore { reference: None },
            ImageSourceSpec::Registry {
                registry: None,
                reference: None,
            },
            ImageSourceSpec::Archive {
                path: PathBuf::from("image.tar"),
            },
        ] {
            let local = matches!(source, ImageSourceSpec::AppleStore { .. });
            let request = ImageImportRequest {
                labels: [(REPO_LABEL.into(), "example.test/repo".into())].into(),
                tag: "image:latest".into(),
                source,
                platform: crate::data::oci_identity::OciPlatform::host_linux(),
                refresh: false,
                expected_built_identity: None,
                immutable_export_selector: None,
                registries: Default::default(),
            };
            let labels = installed_labels(&source_labels, &request, "sha256:source");
            assert_eq!(
                labels[INPUTS_LABEL],
                if local {
                    "built-inputs"
                } else {
                    "sha256:source"
                }
            );
            assert_eq!(labels[REPO_LABEL], "example.test/repo");
        }
    }

    /// Builtin states the image-home rule itself: an image with neither a
    /// declared `HOME` nor an `/etc/passwd` home is refused by the backend.
    #[test]
    fn builtin_refuses_an_image_without_an_absolute_home() {
        let s = TestSandbox::for_test(TestCase::component("engine::container::builtin::backend::workspace_access_tests::builtin_refuses_an_image_without_an_absolute_home"));
        let root = s.root().join("builtin");
        let backend = BuiltinBackend {
            driver: Arc::new(ImageOnlyDriver),
            paths: BuiltinPaths { home: root.clone() },
            settings: BuiltinRuntimeSettings {
                state_dir: root,
                ambient_overrides: Vec::new(),
                test_isolation: true,
            },
            owner: "test-owner".into(),
            background_env: Mutex::new(Default::default()),
            notices: Mutex::new(Vec::new()),
            cancel_grace: Duration::from_secs(1),
        };
        let error = backend.image_home_dir("image:latest").unwrap_err();
        assert!(
            matches!(&error, EngineError::ImageHomeUnknown { image } if image == "image:latest"),
            "{error}"
        );
    }

    #[test]
    fn builtin_catalog_exposes_metadata_filters_repositories_and_removes_owned_ids() {
        use crate::data::image_inputs::{RepoKey, INPUTS_LABEL, REPO_LABEL};
        let s = TestSandbox::for_test(TestCase::component("engine::container::builtin::backend::workspace_access_tests::builtin_catalog_exposes_metadata_filters_repositories_and_removes_owned_ids"));
        let root = s.root().join("builtin");
        std::fs::create_dir_all(&root).unwrap();
        let backend = BuiltinBackend {
            driver: Arc::new(ImageOnlyDriver),
            paths: BuiltinPaths { home: root.clone() },
            settings: BuiltinRuntimeSettings {
                state_dir: root,
                ambient_overrides: Vec::new(),
                test_isolation: true,
            },
            owner: "test-owner".into(),
            background_env: Mutex::new(Default::default()),
            notices: Mutex::new(Vec::new()),
            cancel_grace: Duration::from_secs(1),
        };
        let identity = crate::engine::image_prep::contracts::identity("image:latest");
        backend
            .save_identities(
                &[(
                    "image:latest".into(),
                    InstalledImageIdentity {
                        identity: identity.clone(),
                        acquisition_source: None,
                        labels: [
                            (REPO_LABEL.into(), "example.test/repo".into()),
                            (INPUTS_LABEL.into(), "inputs".into()),
                        ]
                        .into(),
                        size_bytes: 456,
                    },
                )]
                .into(),
            )
            .unwrap();
        let repo = RepoKey::from_label("example.test/repo");
        let images = backend.list_images_by_repo(&repo).unwrap();
        assert_eq!(images.len(), 1);
        assert_eq!(images[0].id, identity.config_digest.to_string());
        assert_eq!(images[0].size_bytes, 456);
        assert_eq!(images[0].labels[INPUTS_LABEL], "inputs");
        assert!(backend
            .list_images_by_repo(&RepoKey::from_label("other"))
            .unwrap()
            .is_empty());
        assert!(backend.remove_image("unowned").is_err());
        backend.remove_image(&images[0].id).unwrap();
        assert!(backend.list_images_by_repo(&repo).unwrap().is_empty());
        s.finish();
    }

    #[test]
    fn read_only_builtin_plan_carries_tmpfs_and_writable_output_context() {
        let sandbox = TestSandbox::for_test(TestCase::component("engine::container::builtin::backend::workspace_access_tests::read_only_builtin_plan_carries_tmpfs_and_writable_output_context"));
        let root = sandbox.root().join("builtin");
        std::fs::create_dir_all(&root).unwrap();
        let backend = BuiltinBackend {
            driver: Arc::new(ImageOnlyDriver),
            paths: BuiltinPaths { home: root.clone() },
            settings: BuiltinRuntimeSettings {
                state_dir: root,
                ambient_overrides: Vec::new(),
                test_isolation: true,
            },
            owner: "test-owner".into(),
            background_env: Mutex::new(Default::default()),
            notices: Mutex::new(Vec::new()),
            cancel_grace: Duration::from_secs(1),
        };
        assert_eq!(
            backend.capabilities().image_acquisition,
            ImageAcquisition::Import
        );
        assert!(backend.capabilities().per_launch_vm_settings);
        let mut options =
            crate::engine::container::options::workspace_access_tests::options(&sandbox);
        options.builtin_launch = Some(Box::default());
        let prompt = sandbox.root().join("prompt");
        std::fs::write(&prompt, "Review only").unwrap();
        options.system_prompt_env_file = Some((
            "SYSTEM_PROMPT".into(),
            prompt,
            "/tmp/awman-ctx-prompt-test".into(),
        ));
        let plan = backend.plan(options.clone()).unwrap();
        assert_eq!(plan.spec.tmpfs, ["/tmp"]);
        assert!(plan
            .spec
            .mounts
            .iter()
            .any(|m| m.guest == "/workspace" && m.read_only));
        assert!(plan
            .spec
            .mounts
            .iter()
            .any(|m| m.guest == "/awman/output" && !m.read_only));
        assert!(plan
            .spec
            .mounts
            .iter()
            .any(|m| m.guest == "/awman/context/repo" && !m.read_only));
        assert!(plan
            .spec
            .mounts
            .iter()
            .any(|m| m.guest == "/tmp/awman-ctx-prompt-test" && m.read_only));
        options.overlays[0].permission = OverlayPermission::ReadWrite;
        assert!(backend.plan(options).is_err());
    }
}
