//! `engine::overlay` — `OverlayEngine`.
//!
//! Consolidates overlay construction and management. Layer 0 *resolves* host
//! paths; this layer *builds* the resolved overlay specs that
//! `ContainerOption::Overlay` accepts.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use crate::data::fs::auth_paths::AuthPathResolver;
use crate::data::fs::overlay_paths::OverlayPathResolver;
use crate::data::fs::skill_library::read_library_meta;
use crate::data::session::{AgentName, Session};
use crate::engine::agent::definition::{AgentDefinition, SettingsMount};
use crate::engine::agent::registry::AgentRegistry;
use crate::engine::auth::credential::{CredentialFile, CredentialFingerprint};
use crate::engine::container::options::{OverlayPermission, OverlaySpec};
use crate::engine::error::EngineError;
use crate::engine::overlay::prerequisite_grants::GrantTarget;

// `ContextScope` and `DirectorySpec` are Layer 0: the overlay grammar in
// `data::config::overlays` parses both, and a Layer 0 parser cannot name a
// Layer 1 type (WI 0114 F-27). Re-exported here for one release so existing
// `engine::overlay::{ContextScope, DirectorySpec}` paths still compile.
pub use crate::data::config::overlays::{ContextScope, DirectorySpec};

/// Carriers remain pending only after a successful overlay build. Any later
/// refusal drops the exact carriers this build staged, including their bytes.
struct PendingSkillCarriers<'a> {
    engine: &'a OverlayEngine,
    paths: Vec<PathBuf>,
}

impl Drop for PendingSkillCarriers<'_> {
    fn drop(&mut self) {
        for path in &self.paths {
            drop(self.engine.take_skill_mount_guard(path));
        }
    }
}

/// A resolved context-directory overlay (host path already ensured-to-exist).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ContextOverlay {
    pub scope: ContextScope,
    pub host_path: PathBuf,
    pub container_path: PathBuf,
    pub permission: OverlayPermission,
}

/// Description of "overlays I want for this command, with these flags".
#[derive(Debug, Default, Clone)]
pub struct OverlayRequest {
    /// The immutable policy shared with admission and session-storage seeding.
    pub host_copy: Option<std::sync::Arc<crate::data::config::host_settings::HostCopyPolicy>>,
    pub cancelled: std::sync::Arc<std::sync::atomic::AtomicBool>,
    /// Inline directory specs (host:container[:perm]).
    pub directories: Vec<DirectorySpec>,
    /// Read-only credential mounts produced only by `ssh()` expressions.
    pub ssh_directories: Vec<DirectorySpec>,
    /// When true, mount all skill directories.
    pub include_all_skills: bool,
    /// Named skills to mount (when `include_all_skills` is false).
    pub named_skills: Vec<String>,
    /// Whether to include agent-settings overlays for `agent`. When `Some`
    /// the engine prepares per-agent host configs (e.g. `~/.claude.json`).
    pub agent: Option<AgentName>,
    /// When `true`, write `skipDangerousModePermissionPrompt: true` into the
    /// prepared Claude `settings.json` (Yolo mode).
    pub yolo: bool,
    /// Override container `$HOME` (defaults to `/root`).
    pub container_home: Option<String>,
    /// Context-directory overlays (global/repo/workflow).
    pub context_overlays: Vec<ContextOverlay>,
    /// Plant refreshable credential files into the staged agent-settings
    /// overlay. This is enabled only for file-delivered container credentials;
    /// passthrough/none auth modes must never cause host credentials to be
    /// copied into a mount.
    pub materialize_credentials: bool,
    /// The definition the option builder already resolved for `agent`, so
    /// overlays read the same definition as the rest of the launch. When
    /// `None`, it is resolved here once per request.
    pub definition: Option<std::sync::Arc<AgentDefinition>>,
}

/// The overlays of a container without an agent (workflow setup and
/// teardown phases): no agent settings, credentials, skills or contexts.
#[derive(Debug, Default, Clone)]
pub struct PhaseOverlayRequest {
    /// Inline directory specs (host:container[:perm]).
    pub directories: Vec<DirectorySpec>,
    /// Read-only credential mounts produced only by `ssh()` expressions.
    pub ssh_directories: Vec<DirectorySpec>,
    /// Override container `$HOME` (defaults to `/root`).
    pub container_home: Option<String>,
}

/// Resolved directory overlay (after canonicalization + tilde expansion).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DirectoryOverlay {
    pub host_path: PathBuf,
    pub container_path: PathBuf,
    pub permission: OverlayPermission,
}

/// Pluggable provider for per-agent file-form keychain artifacts. The
/// production binding shells out to the host OS keychain
/// (`engine::auth::keychain::agent_keychain_files`); tests inject a stub so
/// they don't accidentally read the dev's real macOS keychain.
pub type AgentSecretFilesProvider = std::sync::Arc<
    dyn Fn(&AgentName) -> Vec<crate::engine::auth::keychain::AgentSecretFile> + Send + Sync,
>;

/// Test-injectable source of refreshable credential files. The production
/// implementation reads the descriptor's host source and materializes its
/// refresh-token-free container file; tests can replace it without touching a
/// developer's keychain or host credential file.
pub type AgentCredentialFileProvider =
    std::sync::Arc<dyn Fn(&AgentName) -> Option<CredentialFile> + Send + Sync>;

/// A credential file planted in one retained staged settings directory.
/// Contains no secret material: only the path and a non-reversible fingerprint.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StagedCredentialFile {
    pub agent: AgentName,
    pub path: PathBuf,
    pub root: PathBuf,
    pub fingerprint: CredentialFingerprint,
}

/// One private settings copy staged for a launch, owned by its guard: the
/// copy is removed when the launch (or a failed build) drops it.
#[derive(Debug, Clone)]
pub struct StagedSettings {
    /// The HOME-relative directory it is mounted at (`.claude`, say).
    pub relative: PathBuf,
    /// Where it is mounted in the guest.
    pub guest_path: PathBuf,
    pub guard: crate::engine::container::options::MountGuard,
}

impl StagedSettings {
    /// The copy's read-write mount.
    pub fn overlay(&self) -> OverlaySpec {
        OverlaySpec {
            host_path: self.guard.host_path().to_path_buf(),
            container_path: self.guest_path.clone(),
            permission: OverlayPermission::ReadWrite,
        }
    }
}

/// The overlays one request resolved, with the private settings copies they
/// mount (owned here, so dropping this removes them) and the native skill
/// directories validated for delivery inside one of those copies.
#[derive(Debug, Default)]
pub struct ResolvedOverlays {
    pub overlays: Vec<OverlaySpec>,
    pub credentials: Vec<StagedCredentialFile>,
    /// The login files and folders that awman copied or wrote into this
    /// launch's private settings.
    pub login_files: Vec<PathBuf>,
    pub settings: Vec<StagedSettings>,
    pub settings_skills: Vec<crate::engine::container::options::SettingsSkillMount>,
    pub skill_warnings: Vec<crate::data::skill_warning::SkillWarning>,
    pub skill_sources: Vec<crate::data::skill_warning::SkillSide>,
    pub selected_skills: Option<PathBuf>,
}

pub struct OverlayEngine {
    env: Option<crate::data::config::env::EnvSnapshot>,
    auth_resolver: AuthPathResolver,
    /// Source of file-form host-keychain artifacts to plant into agent
    /// settings overlays (e.g. `~/.gemini/antigravity-cli/...`). Injectable
    /// for testability; defaults to the real host-keychain reader.
    secret_files_provider: AgentSecretFilesProvider,
    credential_provider: AgentCredentialFileProvider,
    skill_carriers:
        std::sync::Mutex<HashMap<PathBuf, crate::engine::container::options::MountGuard>>,
}

impl std::fmt::Debug for OverlayEngine {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OverlayEngine")
            .field("auth_resolver", &self.auth_resolver)
            .finish_non_exhaustive()
    }
}

impl OverlayEngine {
    fn snapshot(&self) -> std::borrow::Cow<'_, crate::data::config::env::EnvSnapshot> {
        self.env
            .as_ref()
            .map(std::borrow::Cow::Borrowed)
            .unwrap_or_else(|| std::borrow::Cow::Owned(crate::engine::host_cli::process_env()))
    }
    /// Turn narrowly scoped workflow grants into container mounts and env.
    /// This is the only grant-to-container boundary.
    pub fn prerequisite_grant_overlays(
        &self,
        target: &GrantTarget<'_>,
        grants: &crate::engine::workflow::prerequisite_grants::PrerequisiteGrants,
    ) -> Result<crate::engine::overlay::prerequisite_grants::GrantOverlays, EngineError> {
        use crate::data::config::overlays::OverlayPermission;
        use crate::data::fs::ssh_keys::SshKeyInventory;
        use crate::data::workflow_prerequisites::{GitRemoteKind, PrerequisiteStepKind};
        use crate::engine::overlay::prerequisite_grants::*;
        use crate::engine::workflow::prerequisite_grants::SshGrant;
        use crate::engine::workflow::step_commands::PushAuth;

        let mut out = GrantOverlays::none();
        let home = target
            .container_home
            .unwrap_or(crate::engine::container::DEFAULT_CONTAINER_HOME);
        // The run-wide fixed identity reaches every setup/teardown container
        // (as `agent_container_env` does every agent container); a
        // `commit_changes` step also takes an identity resolved for its need.
        let identity = match target.step_kind {
            PrerequisiteStepKind::CommitChanges => {
                grants.identity.as_ref().or(grants.run_identity.as_ref())
            }
            _ => grants.run_identity.as_ref(),
        };
        if let Some(identity) = identity {
            out.identity_env = identity_env(identity);
        }
        match target.step_kind {
            PrerequisiteStepKind::CommitChanges => {}
            PrerequisiteStepKind::PushBranch
            | PrerequisiteStepKind::PullBranch
            | PrerequisiteStepKind::CloneRepo => {
                if let (
                    Some(SshGrant::Key {
                        key_path,
                        known_hosts,
                        ..
                    }),
                    Some(remote),
                ) = (&grants.ssh, target.remote)
                {
                    if matches!(remote.kind, GitRemoteKind::Ssh { .. })
                        && grants.allows_ssh(&remote.redacted)
                    {
                        let host_home = self.auth_resolver.home().to_path_buf();
                        let key = SshKeyInventory::validate_key_path(&host_home, key_path)
                            .map_err(EngineError::Data)?;
                        let key_target = PathBuf::from(home)
                            .join(".ssh")
                            .join(GRANT_SSH_KEY_CONTAINER_NAME);
                        out.overlays.push(OverlaySpec {
                            host_path: key.clone(),
                            container_path: key_target.clone(),
                            permission: OverlayPermission::ReadOnly,
                        });
                        let mut kh_target = None;
                        if let Some(known) = known_hosts {
                            let source = SshKeyInventory::validate_key_path(&host_home, known)
                                .map_err(EngineError::Data)?;
                            let scratch = tempfile::Builder::new()
                                .prefix("awman-known-hosts-")
                                .tempdir()
                                .map_err(|e| {
                                    EngineError::Other(format!("create known_hosts copy: {e}"))
                                })?;
                            let copy = scratch.path().join("known_hosts");
                            std::fs::copy(source, &copy).map_err(|e| {
                                EngineError::Other(format!("copy known_hosts: {e}"))
                            })?;
                            #[cfg(unix)]
                            {
                                use std::os::unix::fs::PermissionsExt;
                                std::fs::set_permissions(
                                    &copy,
                                    std::fs::Permissions::from_mode(0o600),
                                )
                                .map_err(|e| {
                                    EngineError::Other(format!("secure known_hosts copy: {e}"))
                                })?;
                            }
                            kh_target = Some(PathBuf::from(home).join(".ssh/known_hosts"));
                            out.overlays.push(OverlaySpec {
                                host_path: copy,
                                container_path: kh_target.clone().unwrap(),
                                permission: OverlayPermission::ReadWrite,
                            });
                            out.scratch = Some(scratch);
                        }
                        out.display.push(format!(
                            "ssh key {} → {} (ro)",
                            key.display(),
                            key_target.display()
                        ));
                        out.push_auth = PushAuth::Ssh {
                            key_path: key_target.display().to_string(),
                            known_hosts: kh_target.map(|p| p.display().to_string()),
                        };
                    }
                }
                if let (Some(token), Some(remote)) = (&grants.token, target.remote) {
                    if matches!(&remote.kind, GitRemoteKind::Https { host } if host.eq_ignore_ascii_case(&token.host))
                        && grants.allows_token(&remote.redacted)
                        && (target.step_kind == PrerequisiteStepKind::CloneRepo
                            || !target
                                .session_git_socket
                                .is_some_and(|listener| listener.matches_url(&remote.redacted)))
                    {
                        out.secret_env
                            .push((GRANT_TOKEN_ENV_GIT.into(), token.secret.clone()));
                        out.env_literals
                            .push(("GIT_TERMINAL_PROMPT".into(), "0".into()));
                        out.display.push("AWMAN_GIT_TOKEN=***".into());
                        out.push_auth = PushAuth::HttpsToken {
                            env_var: GRANT_TOKEN_ENV_GIT.into(),
                        };
                    }
                }
                if let Some(SshGrant::WholeDir { ssh_dir }) = &grants.ssh {
                    if target.remote.is_some_and(|r| {
                        matches!(r.kind, GitRemoteKind::Ssh { .. })
                            && grants.allows_ssh(&r.redacted)
                    }) {
                        out.overlays.push(OverlaySpec {
                            host_path: ssh_dir.clone(),
                            container_path: PathBuf::from(home).join(".ssh"),
                            permission: OverlayPermission::ReadOnly,
                        });
                        out.display.push(format!(
                            "ssh() {} → {}/.ssh (ro)",
                            ssh_dir.display(),
                            home
                        ));
                    }
                }
            }
            PrerequisiteStepKind::CreatePullRequest => {
                out.env_literals
                    .push(("GH_PROMPT_DISABLED".into(), "1".into()));
                if let Some(token) = grants.token.as_ref().filter(|token| {
                    target.remote.is_some_and(|r| {
                        grants.allows_token(&r.redacted)
                            && match &r.kind {
                                GitRemoteKind::Https { host } | GitRemoteKind::Ssh { host } => {
                                    host.eq_ignore_ascii_case(&token.host)
                                }
                                _ => false,
                            }
                    })
                }) {
                    out.secret_env
                        .push((GRANT_TOKEN_ENV_GH.into(), token.secret.clone()));
                    if let Some(remote) = target.remote {
                        let path = if let Some((_, rest)) = remote.redacted.split_once("://") {
                            rest.split_once('/').map(|(_, path)| path)
                        } else {
                            remote.redacted.split_once(':').map(|(_, path)| path)
                        };
                        if let Some(path) = path {
                            out.env_literals.push((
                                "GH_REPO".into(),
                                format!(
                                    "{}/{}",
                                    token.host,
                                    path.trim_matches('/').trim_end_matches(".git")
                                ),
                            ));
                        }
                    }
                    if !token.host.eq_ignore_ascii_case("github.com") {
                        out.env_literals
                            .push(("GH_HOST".into(), token.host.clone()));
                    }
                    out.display.push("GH_TOKEN=***".into());
                }
            }
            _ => {}
        }
        // Git invoked by gh must inherit the same helper too. Seeding a
        // container-local cache over private stdin works across VM boundaries;
        // no host Unix socket or secret-bearing file/env is needed.
        if matches!(
            target.step_kind,
            PrerequisiteStepKind::PushBranch
                | PrerequisiteStepKind::PullBranch
                | PrerequisiteStepKind::CreatePullRequest
        ) {
            if let (Some(listener), Some(remote), PushAuth::None) =
                (target.session_git_socket, target.remote, &out.push_auth)
            {
                if is_http_remote(remote) && listener.matches_url(&remote.redacted) {
                    let socket = crate::engine::git::credential_socket::CONTAINER_CACHE_SOCKET;
                    out.git_cache_seed = Some(listener.cache_seed());
                    out.push_auth = PushAuth::SessionSocket {
                        socket: socket.into(),
                    };
                    out.env_literals.extend([
                        ("GIT_CONFIG_COUNT".into(), "3".into()),
                        ("GIT_CONFIG_KEY_0".into(), "credential.helper".into()),
                        ("GIT_CONFIG_VALUE_0".into(), "".into()),
                        ("GIT_CONFIG_KEY_1".into(), "credential.helper".into()),
                        (
                            "GIT_CONFIG_VALUE_1".into(),
                            format!("cache --socket {socket}"),
                        ),
                        ("GIT_CONFIG_KEY_2".into(), "credential.useHttpPath".into()),
                        ("GIT_CONFIG_VALUE_2".into(), "true".into()),
                    ]);
                    out.display
                        .push("session git credential (private helper)".into());
                }
            }
        }
        if !out.secret_env.is_empty()
            || !matches!(out.push_auth, PushAuth::None)
            || !out.overlays.is_empty()
        {
            if let (Some(repo), Some(remote)) = (target.repo, target.remote) {
                out.env_literals.extend([
                    ("GIT_CONFIG_NOSYSTEM".into(), "1".into()),
                    ("GIT_CONFIG_GLOBAL".into(), "/dev/null".into()),
                    ("GIT_CONFIG_SYSTEM".into(), "/dev/null".into()),
                    ("GIT_TERMINAL_PROMPT".into(), "0".into()),
                ]);
                if target.step_kind != PrerequisiteStepKind::CloneRepo {
                    let isolated = crate::engine::git::GitEngine::new()
                        .isolate_workflow_transport(
                            target.git_source.ok_or_else(|| {
                                EngineError::Git(
                                    "trusted pre-agent Git metadata is unavailable".into(),
                                )
                            })?,
                            grants
                                .ssh_transports
                                .get(&remote.redacted)
                                .map_or(remote.redacted.as_str(), |u| u.expose()),
                        )?;
                    let path = isolated.metadata_dir().to_path_buf();
                    out.overlays.push(OverlaySpec {
                        host_path: path.clone(),
                        container_path: crate::engine::git::remote_push::CONTAINER_WORKFLOW_GIT_DIR
                            .into(),
                        permission: OverlayPermission::ReadWrite,
                    });
                    out.env_literals.push((
                        "GIT_DIR".into(),
                        crate::engine::git::remote_push::CONTAINER_WORKFLOW_GIT_DIR.into(),
                    ));
                    out.env_literals
                        .push(("GIT_WORK_TREE".into(), repo.display().to_string()));
                    out.transport = Some(std::sync::Arc::new(isolated));
                }
            }
        }
        Ok(out)
    }

    pub fn new(session: &Session) -> Result<Self, EngineError> {
        let auth_resolver = AuthPathResolver::at_home(
            session
                .env()
                .home_dir()
                .ok_or(crate::data::error::DataError::HomeNotFound)?,
        );
        let env = session.env().clone();
        let credential_provider = default_credential_provider(auth_resolver.clone(), env.clone());
        Ok(Self {
            env: Some(session.env().clone()),
            auth_resolver,
            secret_files_provider: default_secret_files_provider(env),
            credential_provider,
            skill_carriers: std::sync::Mutex::new(HashMap::new()),
        })
    }

    pub fn with_auth_resolver(auth_resolver: AuthPathResolver) -> Self {
        let env = crate::engine::host_cli::process_env();
        let credential_provider = default_credential_provider(auth_resolver.clone(), env.clone());
        Self {
            env: None,
            auth_resolver,
            secret_files_provider: default_secret_files_provider(env),
            credential_provider,
            skill_carriers: std::sync::Mutex::new(HashMap::new()),
        }
    }

    pub fn with_env(mut self, env: crate::data::config::env::EnvSnapshot) -> Self {
        self.env = Some(env);
        self
    }

    /// Replace the keychain provider. Used in tests to substitute a stub for
    /// the OS-keychain reader so the test suite stays deterministic and never
    /// reads a developer's real credentials.
    pub fn with_secret_files_provider(mut self, provider: AgentSecretFilesProvider) -> Self {
        self.secret_files_provider = provider;
        self
    }

    /// Replace the refreshable-credential source. Tests use this to avoid any
    /// host credential read while exercising staging behaviour.
    pub fn with_credential_provider(mut self, provider: AgentCredentialFileProvider) -> Self {
        self.credential_provider = provider;
        self
    }

    /// Directory expressions are untrusted; the separately supplied mounts
    /// are authored by the command (outputs and verified worktree metadata).
    /// An agent's overlays need [`Self::build_scoped_profile_overlays`],
    /// whose result owns its settings copies.
    pub fn build_scoped_overlays(
        &self,
        session: &Session,
        request: PhaseOverlayRequest,
        lease_scope: Option<&Path>,
        command_mounts: &[DirectorySpec],
    ) -> Result<Vec<OverlaySpec>, EngineError> {
        let request = OverlayRequest {
            directories: request.directories,
            ssh_directories: request.ssh_directories,
            container_home: request.container_home,
            ..Default::default()
        };
        let resolved = self.build_scoped_profile_overlays(
            session,
            &request,
            lease_scope,
            command_mounts,
            None,
        )?;
        Ok(resolved.overlays)
    }

    /// Build the resolved overlay set for a request. Deduplicated by
    /// canonicalized host path; most restrictive permission wins. In a named
    /// project each context directory keeps its own mount instead (see
    /// `project_contexts`). The result owns the agent's settings copies.
    /// Profile mounts replace only the provider settings delivery. Other
    /// overlays and skill resolution still use the common path.
    pub fn build_scoped_profile_overlays(
        &self,
        session: &Session,
        request: &OverlayRequest,
        lease_scope: Option<&Path>,
        command_mounts: &[DirectorySpec],
        profile: Option<&crate::engine::agent::profile_state::ProfileRunState>,
    ) -> Result<ResolvedOverlays, EngineError> {
        let lease_scope = lease_scope
            .map(std::fs::canonicalize)
            .transpose()
            .map_err(|e| EngineError::Config(format!("lease mount scope: {e}")))?;
        let mut by_key: HashMap<String, OverlaySpec> = HashMap::new();
        let mut staged_credentials = Vec::new();
        let mut login_files = Vec::new();
        let mut settings = Vec::new();
        let mut settings_keys = std::collections::HashSet::new();
        // (settings mount, skill mount) guest paths, validated below.
        let mut nested_skills = Vec::new();
        let project_context_home = ProjectContextHome::resolve(session)?;

        // 1. The typed ssh() grant takes the canonical SSH destination when
        // another overlay names the same host source. General user directories
        // and command-authored mounts follow it.
        for (spec, command_authored, ssh_grant) in request
            .ssh_directories
            .iter()
            .map(|s| (s, false, true))
            .chain(request.directories.iter().map(|s| (s, false, false)))
            .chain(command_mounts.iter().map(|s| (s, true, false)))
        {
            if ssh_grant {
                let expected = session.env().home_dir().map(|home| home.join(".ssh"));
                if expected
                    .as_ref()
                    .is_none_or(|path| spec.host != path.to_string_lossy())
                    || spec.container != "~/.ssh"
                    || spec.permission != OverlayPermission::ReadOnly
                {
                    return Err(EngineError::Config("invalid ssh() mount grant".into()));
                }
                let source = std::fs::symlink_metadata(&spec.host).map_err(|e| {
                    EngineError::Config(format!("ssh() host directory is unavailable: {e}"))
                })?;
                if !source.file_type().is_dir() {
                    return Err(EngineError::Config(
                        "ssh() host path must be a real directory, not a symlink".into(),
                    ));
                }
            }
            let resolved = self.resolve_user_overlay(
                spec,
                session.working_dir(),
                request.container_home.as_deref(),
            )?;
            if !command_authored
                && lease_scope
                    .as_ref()
                    .is_some_and(|root| !resolved.host_path.starts_with(root))
            {
                return Err(EngineError::Config(
                    "lease directory overlay must stay within its workspace".into(),
                ));
            }
            project_context_home.refuse_source(&resolved.host_path)?;
            // WI 0045: no general overlay, in any session or container kind
            // (agents, setup/teardown phases, background steps), may mount
            // awman's own state; a named project also refuses credential stores.
            if ssh_grant {
                // The typed grant covers only the SSH store, never an alias
                // into awman's own config or data home.
                crate::engine::container::options::refuse_protected_overlay_source(
                    &resolved.host_path,
                    session.env(),
                    false,
                )?;
            } else if !command_authored {
                crate::engine::container::options::refuse_protected_overlay_source(
                    &resolved.host_path,
                    session.env(),
                    session.project_membership().is_some(),
                )?;
            }
            let key = OverlayPathResolver::conflict_key(&resolved.host_path);
            insert_or_merge(&mut by_key, key, resolved);
        }

        // Resolve the agent once for both the settings and the skills
        // overlays. An agent that does not resolve gets neither (warned
        // below for skills), exactly as an unknown name always has.
        let definition = request.definition.clone().or_else(|| {
            request.agent.as_ref().and_then(|agent| {
                AgentRegistry::resolve_for_session(session, agent)
                    .ok()
                    .map(|resolved| resolved.definition())
            })
        });

        // 2. Agent settings overlays. Forward the yolo flag so Claude's
        //    settings sanitization can inject the bypass-permissions overlay,
        //    and the request's container_home so settings paths agree with
        //    user-supplied overlays.
        if let Some(agent) = &request.agent {
            let container_home = request
                .container_home
                .as_deref()
                .unwrap_or(crate::engine::container::DEFAULT_CONTAINER_HOME);
            let (mut agent_overlays, mut staged) = if let Some(profile) = profile {
                self.profile_settings_overlays(
                    agent,
                    definition
                        .as_deref()
                        .ok_or_else(|| EngineError::Config("profile definition absent".into()))?,
                    profile,
                    container_home,
                    request.materialize_credentials,
                    &mut login_files,
                )?
            } else {
                (Vec::new(), Vec::new())
            };
            if let Some(definition) = definition.as_deref().filter(|def| {
                profile.is_none()
                    || def
                        .profile_state
                        .as_ref()
                        .is_some_and(|s| s.fresh_settings())
            }) {
                let data_home = crate::data::fs::data_paths::data_home(session.env())?;
                let policy = match &request.host_copy {
                    Some(policy) => policy.clone(),
                    None => {
                        self.host_copy_policy(&session.effective_config(), agent, definition)?
                    }
                };
                let (staged_settings, credentials) = self.agent_settings_overlays(
                    agent,
                    definition,
                    Path::new(container_home),
                    &data_home,
                    agent_settings::SettingsDelivery {
                        yolo: request.yolo,
                        materialize_credentials: request.materialize_credentials,
                        project: session.project_membership().is_some(),
                        policy: &policy,
                        cancelled: &request.cancelled,
                    },
                )?;
                agent_overlays.extend(staged_settings.iter().map(StagedSettings::overlay));
                let logins = definition
                    .host_settings
                    .iter()
                    .flat_map(|spec| &spec.login_paths);
                for login in logins {
                    login_files.extend(staged_settings.iter().filter_map(|staged| {
                        let inside = Path::new(login).strip_prefix(&staged.relative).ok()?;
                        let path = staged.guard.host_path().join(inside);
                        path.symlink_metadata().is_ok().then_some(path)
                    }));
                }
                settings = staged_settings;
                staged.extend(credentials);
            }
            staged_credentials.extend(staged);
            for spec in agent_overlays {
                let key = OverlayPathResolver::conflict_key(&spec.host_path);
                settings_keys.insert(key.clone());
                insert_or_merge(&mut by_key, key, spec);
            }
        }

        // Resolve one skill set, then compose its mounts with private settings.
        let mut skill_warnings = Vec::new();
        let mut skill_sources = Vec::new();
        let mut selected_skills = None;
        let mut pending_skills = PendingSkillCarriers {
            engine: self,
            paths: Vec::new(),
        };
        if let Some(agent) = &request.agent {
            let delivery = if session.project_membership().is_some() {
                let pin = session.project().ok_or_else(|| {
                    EngineError::Config("project skills require an admitted setup root".into())
                })?;
                let selection = crate::data::fs::skill_dirs::select_setup_source(
                    crate::data::fs::skill_dirs::SetupSelectionInput {
                        setup_root: &pin.setup_root,
                        setup_dir: session.effective_config().skills_setup_dir(),
                        repo_skill_discovery: definition
                            .as_deref()
                            .and_then(|def| def.repo_skill_discovery.as_deref()),
                        repo_label: pin.primary_binding().slug.as_str(),
                    },
                );
                selected_skills = selection.selected.clone();
                let dirs = crate::data::fs::skill_dirs::SkillDirs::from_setup_selection(
                    session.env(),
                    selection,
                )?;
                self.resolved_skill_overlays(
                    &dirs,
                    definition.as_deref(),
                    agent,
                    request.include_all_skills,
                    &request.named_skills,
                    &request.container_home,
                )?
            } else {
                self.skill_overlays_for_with_env(
                    session.env(),
                    definition.as_deref(),
                    agent,
                    request.include_all_skills,
                    &request.named_skills,
                    &request.container_home,
                )?
            };
            pending_skills
                .paths
                .extend(delivery.overlays.iter().map(|spec| spec.host_path.clone()));
            skill_warnings.extend(delivery.warnings);
            skill_sources = delivery.sources;
            if profile.is_none() {
                if let Some(definition) = definition.as_deref() {
                    skill_warnings.extend(skills::host_skill_warnings(
                        session.env(),
                        definition,
                        agent,
                        &skill_sources,
                    ));
                }
            }
            for spec in delivery.overlays {
                nested_skills.extend(self.prepare_nested_skill_mount(
                    &by_key,
                    &settings_keys,
                    &spec,
                )?);
                let key = OverlayPathResolver::conflict_key(&spec.host_path);
                insert_or_merge(&mut by_key, key, spec);
            }
        }

        // 4. Context-directory overlays.
        let contexts = request.context_overlays.iter().map(|ctx| OverlaySpec {
            host_path: ctx.host_path.clone(),
            container_path: ctx.container_path.clone(),
            permission: ctx.permission,
        });
        let mut out: Vec<OverlaySpec> = if session.project_membership().is_some() {
            project_contexts::combine(
                by_key.into_values().collect(),
                contexts.collect(),
                &crate::data::fs::context_dirs::ContextDirResolver::from_env(session.env())
                    .map_err(EngineError::Data)?
                    .awman_home()
                    .join("context")
                    .join("repo"),
            )?
        } else {
            for spec in contexts {
                let key = OverlayPathResolver::conflict_key(&spec.host_path);
                insert_or_merge(&mut by_key, key, spec);
            }
            by_key.into_values().collect()
        };
        for spec in &mut out {
            self.validate_mount_source(&spec.host_path)?;
            if lease_scope.is_some() {
                spec.host_path = std::fs::canonicalize(&spec.host_path)
                    .map_err(|e| EngineError::io(&spec.host_path, e))?;
                let metadata = std::fs::metadata(&spec.host_path)
                    .map_err(|e| EngineError::io(&spec.host_path, e))?;
                if !metadata.is_file() && !metadata.is_dir() {
                    return Err(EngineError::Config(
                        "lease mounts must be regular files or directories".into(),
                    ));
                }
            }
        }
        out.sort_by(|a, b| {
            a.host_path
                .cmp(&b.host_path)
                .then_with(|| a.container_path.cmp(&b.container_path))
        });
        // Pair the final specs: lease mounts may have been canonicalized.
        let mount_at = |guest: &Path| {
            out.iter()
                .find(|spec| spec.container_path == guest)
                .cloned()
                .ok_or_else(|| EngineError::Config("a nested skill mount was lost".into()))
        };
        let settings_skills = nested_skills
            .iter()
            .map(|(parent, skill): &(PathBuf, PathBuf)| {
                Ok(crate::engine::container::options::SettingsSkillMount::new(
                    mount_at(parent)?,
                    mount_at(skill)?,
                ))
            })
            .collect::<Result<_, EngineError>>()?;
        pending_skills.paths.clear();
        Ok(ResolvedOverlays {
            overlays: out,
            credentials: staged_credentials,
            login_files,
            settings,
            settings_skills,
            skill_warnings,
            skill_sources,
            selected_skills,
        })
    }

    fn validate_mount_source(&self, path: &Path) -> Result<(), EngineError> {
        let host = OverlayPathResolver::canonicalize_lossy(path);
        let daemon = crate::data::fs::data_paths::DataPaths::from_env(&self.snapshot())
            .map_err(EngineError::Data)?
            .daemon()
            .root()
            .to_path_buf();
        let daemon = OverlayPathResolver::canonicalize_lossy(&daemon);
        if host.starts_with(&daemon) || daemon.starts_with(&host) {
            return Err(EngineError::Other(
                "daemon control paths cannot be mounted into an agent".into(),
            ));
        }
        // An agent that can write a trust store approves its own setup.
        let home =
            crate::data::fs::data_paths::data_home(&self.snapshot()).map_err(EngineError::Data)?;
        for store in [
            crate::data::fs::agent_trust::TrustStore::path_for(&home),
            crate::data::fs::agent_trust::AwManifestTrustStore::path_for(&home),
        ] {
            if OverlayPathResolver::canonicalize_lossy(&store).starts_with(&host) {
                return Err(EngineError::Other(
                    "awman's approval records cannot be mounted into an agent".into(),
                ));
            }
        }
        Ok(())
    }

    /// Resolve a single user-supplied overlay spec into its canonical form.
    ///
    /// Relative host paths are resolved against `cwd` (the session's working
    /// directory), not the process's current directory.
    ///
    /// Fails fast when the host path does not exist on disk. Without this
    /// guard, Docker would auto-create an empty bind-mount source at run
    /// time and silently break tools that expect real content there
    /// (e.g. `ssh()` against a missing `~/.ssh`).
    pub fn resolve_user_overlay(
        &self,
        spec: &DirectorySpec,
        cwd: &Path,
        container_home: Option<&str>,
    ) -> Result<OverlaySpec, EngineError> {
        // Containers use Unix paths even when the host is Windows. Allow
        // paths starting with ~/ too (expanded below).
        if !spec.container.starts_with('/') && !spec.container.starts_with("~/") {
            return Err(EngineError::Other(format!(
                "overlay container path '{}' must be absolute",
                spec.container
            )));
        }
        let host_abs = OverlayPathResolver::make_absolute_with_cwd(&spec.host, cwd);
        let host_canon = OverlayPathResolver::canonicalize_lossy(&host_abs);
        self.validate_mount_source(&host_canon)?;
        if !host_canon.exists() {
            return Err(EngineError::Other(format!(
                "overlay host path '{}' does not exist (resolved to '{}')",
                spec.host,
                host_canon.display()
            )));
        }
        // Expand ~/ in container path to the container home directory.
        let container_path = if spec.container.starts_with("~/") {
            let home = container_home.unwrap_or(crate::engine::container::DEFAULT_CONTAINER_HOME);
            format!("{}{}", home, &spec.container[1..])
        } else {
            spec.container.clone()
        };
        let overlay = OverlaySpec {
            host_path: host_canon,
            container_path: PathBuf::from(container_path),
            permission: spec.permission,
        };
        crate::engine::container::options::reject_runtime_control_mounts(
            std::slice::from_ref(&overlay),
            Some(&self.snapshot()),
            &[],
        )?;
        Ok(overlay)
    }
}

/// Validate one segment of a `skill(...)` reference (a plain skill name, a
/// library name, or a skill name inside a library) as a single, contained
/// path component.
///
/// The overlay parser applies the same rule, but named skills also reach this
/// function from config files and the API, so containment is re-checked here:
/// an empty, `.`, or `..` segment would otherwise be joined onto a host path
/// and resolve to a directory the reference was never meant to name (e.g.
/// `skill(lib/..)` mounting the whole managed clone, `.git/` included).
fn validate_skill_reference_segment(segment: &str, name: &str) -> Result<(), EngineError> {
    let mut components = Path::new(segment).components();
    let first = components.next();
    let contained =
        matches!(first, Some(std::path::Component::Normal(_))) && components.next().is_none();
    if !contained {
        return Err(EngineError::Other(format!(
            "named skill '{name}' has an invalid path segment '{segment}'; segments must not be \
             empty, '.', '..', or contain a path separator"
        )));
    }
    Ok(())
}

/// Validate a persisted library `subdir` as a relative path *inside* the
/// managed clone and return its normalized form. Rejects empty values and any
/// absolute/root/prefix, `.`, or `..` component so a crafted `.awman.json`
/// (or `--subdir` value that produced it) can never turn a library mount into
/// a host path outside `skill_dirs.library_dir(<slug>)`. Mirrors the
/// containment rule applied by the command-layer pull orchestration.
fn validate_library_subdir(subdir: &str) -> Result<PathBuf, EngineError> {
    let mut normalized = PathBuf::new();
    let mut components = 0;
    for component in Path::new(subdir).components() {
        match component {
            std::path::Component::Normal(part) => {
                normalized.push(part);
                components += 1;
            }
            _ => {
                return Err(EngineError::Other(format!(
                    "skill library subdir '{subdir}' must be a relative path inside the \
                     library (no absolute, '.', or '..' components)"
                )));
            }
        }
    }
    if components == 0 {
        return Err(EngineError::Other(
            "skill library subdir must not be empty".to_string(),
        ));
    }
    Ok(normalized)
}

fn insert_or_merge(map: &mut HashMap<String, OverlaySpec>, key: String, spec: OverlaySpec) {
    use std::collections::hash_map::Entry;
    match map.entry(key) {
        Entry::Occupied(mut e) => {
            // Most restrictive permission wins.
            let existing = e.get_mut();
            if matches!(spec.permission, OverlayPermission::ReadOnly)
                && matches!(existing.permission, OverlayPermission::ReadWrite)
            {
                existing.permission = OverlayPermission::ReadOnly;
            }
            // Keep the existing container path; first writer wins for clarity.
        }
        Entry::Vacant(e) => {
            e.insert(spec);
        }
    }
}

// ─── Module layout (WI 0114 F-51) ───────────────────────────────────────────
//
// The engine keeps its types and its entry points here; the staging work is
// split by what is being staged. All private: `OverlayEngine` is declared in
// this file, so the module's public surface is unchanged.
mod agent_settings;
pub(crate) use agent_settings::apply_native_settings_patch;
pub(crate) use agent_settings::overlaps_protected_root as seed_overlaps_protected_root;
pub use agent_settings::HostSettingsInventory;
mod claude;
mod credential_file;
pub mod prerequisite_grants;
mod project_contexts;
use project_contexts::ProjectContextHome;
mod skills;
pub use skills::{SkillDelivery, SkillDeliveryCheck, SkillStatus};

pub(crate) use claude::*;
pub(crate) use credential_file::*;

/// An `http://` or `https://` remote: the only kind the session credential
/// socket serves (its listener refuses every other protocol and host).
fn is_http_remote(remote: &crate::data::workflow_prerequisites::GitRemoteUrl) -> bool {
    let lower = remote.redacted.to_ascii_lowercase();
    lower.starts_with("https://") || lower.starts_with("http://")
}
