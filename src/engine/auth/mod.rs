//! `engine::auth` — `AuthEngine`. Consolidates host-side agent credential
//! resolution and the daemon network listener's credentials: named API keys
//! ([`api_keys::ApiKeyStore`], hashes only) and its self-signed TLS identity
//! ([`tls`], SANs from `daemon.network.listeners.*.tlsSans`).

use std::path::PathBuf;
use std::time::SystemTime;

use ring::digest;
use ring::rand::{SecureRandom, SystemRandom};

use crate::data::config::agents::AgentAuthMode;
use crate::data::fs::api_paths::ApiPaths;
use crate::data::fs::auth_paths::AuthPathResolver;
use crate::data::session::{AgentName, Session};
use crate::engine::error::EngineError;

pub mod api_keys;
pub mod credential;
pub mod device_flow;
pub mod github_token;
pub mod host_secret_command;
pub mod keychain;
pub mod redaction;
pub mod redaction_proof;
pub mod tls;

pub use api_keys::{ApiKeyStore, KeyVerdict};
pub use tls::TlsIdentity;

use credential::{CredentialFingerprint, CredentialReadError, RefreshableCredentialSpec};

/// Map an awman credential env-var name to its well-known service name, or
/// `None` when awman has no mapping for it.
///
/// This is the canonical source of the credential→service table, shared by
/// every runtime. Callers that need to detect "does this declared env var cover
/// the same auth service as a keychain credential?" use this function to
/// compare services by name rather than by hardcoded var pairs.
pub fn service_for_credential(key: &str) -> Option<&'static str> {
    match key {
        // Anthropic — API key and OAuth token. Both vars authenticate the
        // same provider so both map to the same service here.
        "ANTHROPIC_API_KEY" | "CLAUDE_CODE_OAUTH_TOKEN" => Some("anthropic"),
        "OPENAI_API_KEY" => Some("openai"),
        "COPILOT_GITHUB_TOKEN" | "GH_TOKEN" | "GITHUB_TOKEN" => Some("github"),
        "GEMINI_API_KEY" | "GOOGLE_API_KEY" => Some("google"),
        "AWS_ACCESS_KEY_ID" | "AWS_SECRET_ACCESS_KEY" => Some("aws"),
        "GROQ_API_KEY" => Some("groq"),
        "MISTRAL_API_KEY" => Some("mistral"),
        _ => None,
    }
}

/// Status of an agent's host-side credential discovery.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentCredentialStatus {
    pub agent: AgentName,
    pub config_file_present: bool,
    pub settings_dir_present: bool,
    pub keychain_env_vars: Vec<String>,
    /// True when this agent has a refresh descriptor (file-delivered,
    /// refreshable credential).
    pub refreshable: bool,
    /// Absolute expiry of the host credential, when it is readable and states
    /// one. Populated only for refreshable agents.
    pub expires_at: Option<SystemTime>,
    /// Why the host credential could not be read, when it could not. `None`
    /// when the credential read fine (or the agent is not refreshable).
    pub read_error: Option<CredentialReadError>,
}

/// How an agent's resolved credentials are delivered to its runtime.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum CredentialDelivery {
    /// Today's behaviour: values ride `-e KEY` plus the child's environment.
    /// Every agent without a descriptor, and `auth: passthrough` /
    /// `auth: none`.
    #[default]
    Env,
    /// Claude under `auth: keychain`. The staged
    /// credential file carries the secret; `env_vars` is empty in this case.
    ///
    /// NOTE for downstream steps: the [`RefreshableCredentialDelivery`] carried
    /// here is produced by [`AuthEngine::resolve_agent_auth`] **before** the
    /// overlay is staged, so its path fields are placeholders — it is a
    /// *discriminant only*. The authoritative `RefreshableCredentialDelivery`
    /// (with real `staged_path`/`staged_root`/`initial_fingerprint`) is built by
    /// the overlay/agent-engine step from the staged `CredentialFile`. Never
    /// read this variant's paths.
    File(RefreshableCredentialDelivery),
}

/// Credentials resolved for one agent launch.
#[derive(Clone, Default, PartialEq, Eq)]
pub struct AgentCredentials {
    /// Env-var pairs to inject. MUST be empty when `delivery` is `File` — that
    /// emptiness is the mechanical guarantee that `CLAUDE_CODE_OAUTH_TOKEN`
    /// cannot be emitted alongside the credential file and mask it (Claude ranks
    /// the env var above the file).
    pub env_vars: Vec<(String, String)>,
    pub delivery: CredentialDelivery,
}

impl std::fmt::Debug for AgentCredentials {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AgentCredentials")
            .field("delivery", &self.delivery)
            .finish_non_exhaustive()
    }
}
/// A file-delivered credential for one container launch. Carries **no secret**:
/// the secret lives only in the staged file. The value travels
/// auth → agent engine → container options → backend `build()` → lease.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RefreshableCredentialDelivery {
    /// Agent this credential belongs to.
    pub agent: AgentName,
    /// Descriptor lookup key, equal to `agent.as_str()`. Kept separate so the
    /// monitor can find the `&'static RefreshableCredentialSpec` without holding
    /// a reference across the option bag.
    pub spec_agent: &'static str,
    /// The env-var name this credential would occupy under legacy env delivery.
    /// Used ONLY for the `service_for_credential` dedup lookup.
    pub credential_env_key: &'static str,
    /// ABSOLUTE path of the staged credential file on the host — the staged
    /// `~/.claude` TempDir root joined with `CredentialFile::relative_path`.
    /// This path IS allowed in logs and `-v` mount rendering; its CONTENTS are
    /// not (INV-5). Empty on the discriminant-only value the auth layer emits.
    pub staged_path: PathBuf,
    /// Directory the atomic rename must happen inside (the staged `~/.claude`
    /// root). Always `staged_path.parent()`; stored explicitly so the monitor
    /// never has to re-derive it. Empty on the discriminant-only value.
    pub staged_root: PathBuf,
    /// Fingerprint of the snapshot the file was first written from. Zeroed on
    /// the discriminant-only value the auth layer emits.
    pub initial_fingerprint: CredentialFingerprint,
}

impl RefreshableCredentialDelivery {
    /// A discriminant-only value with placeholder paths, produced by
    /// [`AuthEngine::resolve_agent_auth`] to flag that an agent takes
    /// file delivery. The staging step replaces it with the authoritative
    /// value; the path fields here MUST NOT be consumed.
    fn discriminant(agent: &AgentName, spec: &'static RefreshableCredentialSpec) -> Self {
        Self {
            agent: agent.clone(),
            spec_agent: spec.agent,
            credential_env_key: spec.credential_env_key,
            staged_path: PathBuf::new(),
            staged_root: PathBuf::new(),
            initial_fingerprint: CredentialFingerprint::zeroed(),
        }
    }
}

/// Newtype around a generated API key (32 random bytes encoded as 64-char
/// lowercase hex). Its `Debug` output never shows the key.
#[derive(Clone)]
pub struct ApiKey(String);

impl std::fmt::Debug for ApiKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("ApiKey(<redacted>)")
    }
}

impl ApiKey {
    pub fn from_string(s: impl Into<String>) -> Self {
        Self(s.into())
    }
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// Newtype around an API key hash (hex-encoded SHA-256).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ApiKeyHash(String);

impl ApiKeyHash {
    pub fn as_str(&self) -> &str {
        &self.0
    }
    pub fn from_hex(s: impl Into<String>) -> Self {
        Self(s.into())
    }
}

/// PEM-encoded TLS material.
#[derive(Clone, PartialEq, Eq)]
pub struct TlsMaterial {
    pub cert_pem: String,
    pub key_pem: String,
    pub fingerprint_sha256_hex: String,
}

/// The private key never reaches a log line through `{:?}`.
impl std::fmt::Debug for TlsMaterial {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TlsMaterial")
            .field("cert_pem", &self.cert_pem)
            .field("key_pem", &"<redacted>")
            .field("fingerprint_sha256_hex", &self.fingerprint_sha256_hex)
            .finish()
    }
}

#[derive(Debug, Clone)]
pub struct AuthEngine {
    env: crate::data::config::env::EnvSnapshot,
    auth_paths: AuthPathResolver,
    api_paths: ApiPaths,
}

impl AuthEngine {
    pub fn new(session: &Session) -> Result<Self, EngineError> {
        let auth_paths = AuthPathResolver::at_home(
            session
                .env()
                .home_dir()
                .ok_or(crate::data::error::DataError::HomeNotFound)?,
        );
        let api_paths = ApiPaths::from_env(session.env()).map_err(EngineError::Data)?;
        Ok(Self {
            env: session.env().clone(),
            auth_paths,
            api_paths,
        })
    }

    pub fn with_paths(auth_paths: AuthPathResolver, api_paths: ApiPaths) -> Self {
        Self {
            env: crate::engine::host_cli::process_env(),
            auth_paths,
            api_paths,
        }
    }

    pub fn api_paths(&self) -> &ApiPaths {
        &self.api_paths
    }

    // ── Workflow prerequisite credentials (WI 0149) ─────────────────────────

    /// A resolver for the GitHub token sources a workflow prerequisite may use.
    pub fn github_token_resolver(
        &self,
        opts: github_token::GitHubTokenResolverOptions,
    ) -> github_token::GitHubTokenResolver {
        github_token::GitHubTokenResolver::new(opts).with_env_snapshot(self.env.clone())
    }

    /// The sole constructor of a prerequisite host command; see
    /// [`host_secret_command`] for the hardening it applies.
    pub fn host_secret_command(
        &self,
        opts: host_secret_command::HostSecretCommandOptions,
    ) -> Result<host_secret_command::HostSecretCommand, host_secret_command::HostSecretCommandError>
    {
        host_secret_command::HostSecretCommand::new_in(opts, self.env.clone())
    }

    /// Whether the host `gh` is installed and logged in to `host` (shared by
    /// `poll_ci` and the prerequisite preflight).
    pub fn host_gh_authenticated(host: &str) -> bool {
        github_token::GitHubTokenResolver::host_gh_authenticated(host)
    }

    // ── Agent credential discovery ──────────────────────────────────────────

    /// Inspect the host for the agent's credentials. Always returns a status
    /// (never errors when files are absent).
    pub fn list_agent_credentials(
        &self,
        agent: &AgentName,
    ) -> Result<AgentCredentialStatus, EngineError> {
        let paths = self.auth_paths.resolve(agent.as_str());
        let config_file_present = paths
            .config_file
            .as_ref()
            .map(|p| p.exists())
            .unwrap_or(false);
        let settings_dir_present = paths
            .settings_dir
            .as_ref()
            .map(|p| p.exists())
            .unwrap_or(false);
        let keychain = keychain::agent_keychain_credentials_in(&self.env, agent);
        // For refreshable agents, read the descriptor's source to surface
        // time-to-expiry / readability for `awman ready`. Never holds the secret
        // past this scope. Hermetic in tests: an absent host file/keychain entry
        // yields `read_error = Some(NotFound)`, not a panic.
        let (refreshable, expires_at, read_error) = match keychain::refreshable_spec_for(agent) {
            Some(spec) => {
                let source = (spec.source)(&self.auth_paths);
                match credential::read_claude_credential_in(&self.env, &source) {
                    Ok(snap) => (true, (spec.expiry)(&snap), None),
                    Err(err) => (true, None, Some(err)),
                }
            }
            None => (false, None, None),
        };
        Ok(AgentCredentialStatus {
            agent: agent.clone(),
            config_file_present,
            settings_dir_present,
            keychain_env_vars: keychain.into_iter().map(|(k, _)| k).collect(),
            refreshable,
            expires_at,
            read_error,
        })
    }

    /// Look up keychain credentials only. Always **env** delivery.
    pub fn agent_keychain_credentials(
        &self,
        agent: &AgentName,
    ) -> Result<AgentCredentials, EngineError> {
        Ok(AgentCredentials {
            env_vars: keychain::agent_keychain_credentials_in(&self.env, agent),
            delivery: CredentialDelivery::Env,
        })
    }

    /// Kill-switch env delivery for a refreshable agent: read the descriptor's
    /// cross-platform host source and deliver the access token via its env key.
    ///
    /// This is what `authRefresh.enabled: false` uses instead of the staged
    /// credential file. Because the host `.credentials.json` is always
    /// denylisted from the mount (INV-2), a non-macOS container would otherwise
    /// receive no credential at all in disabled mode; reading the access token
    /// here and delivering it as `CLAUDE_CODE_OAUTH_TOKEN` restores the
    /// pre-WI-0107 env behaviour on every platform (HIGH-6). The secret rides
    /// the existing name-only `-e KEY` transport, never argv (INV-5). Falls back
    /// to the legacy keychain env path if the descriptor source is unreadable.
    fn refreshable_env_credentials(
        &self,
        agent: &AgentName,
    ) -> Result<AgentCredentials, EngineError> {
        if let Some(spec) = keychain::refreshable_spec_for(agent) {
            let source = (spec.source)(&self.auth_paths);
            match credential::read_claude_credential_in(&self.env, &source) {
                Ok(snapshot) => {
                    return Ok(AgentCredentials {
                        env_vars: vec![(
                            spec.credential_env_key.to_string(),
                            snapshot.secret.expose().to_string(),
                        )],
                        delivery: CredentialDelivery::Env,
                    });
                }
                Err(reason) => {
                    tracing::warn!(
                        agent = %agent,
                        reason = %reason,
                        "authRefresh disabled: could not read host credential for env delivery; \
                         falling back to legacy keychain env path"
                    );
                }
            }
        }
        self.agent_keychain_credentials(agent)
    }

    /// Composite resolver: keychain credentials gated on the repo `auth` mode.
    ///
    /// - `keychain` (default) — inject host keychain credentials. Part-A dedup
    ///   is applied later at `ResolvedContainerOptions::resolve` time.
    /// - `passthrough` — skip keychain injection entirely; the repo must
    ///   supply credentials via `env(VAR)` overlays.  Declared `env()` overlays
    ///   still apply.
    /// - `none` — no KEYCHAIN credential injection; declared `env()` overlays
    ///   still apply.
    ///
    /// The Layer-2 `auto_agent_auth_accepted` consent flag is a separate concern;
    /// this method only resolves *which* credentials to inject.
    pub fn resolve_agent_auth(
        &self,
        session: &Session,
        agent: &AgentName,
    ) -> Result<AgentCredentials, EngineError> {
        let definition =
            crate::engine::agent::registry::AgentRegistry::resolve_for_session(session, agent)?;
        self.resolve_agent_auth_for(session, agent, &definition)
    }

    /// The secret values that a launch of `agent` would deliver now, in
    /// whichever way it delivers them: in the environment, or in a login file
    /// that awman writes for the agent (the values of
    /// [`redaction::login_values`]). For proving which values an earlier run
    /// was given, never for a launch.
    pub(crate) fn credential_values(
        &self,
        session: &Session,
        agent: &AgentName,
        definition: &crate::engine::agent::ResolvedAgent,
    ) -> Result<Vec<credential::SecretString>, EngineError> {
        let credentials = self.resolve_agent_auth_for(session, agent, definition)?;
        let mut values: Vec<_> = credentials
            .env_vars
            .into_iter()
            .map(|(_, value)| credential::SecretString::new(value))
            .collect();
        let mut files = Vec::new();
        if matches!(credentials.delivery, CredentialDelivery::File(_)) {
            let written = keychain::refreshable_spec_for(agent).and_then(|spec| {
                let source = (spec.source)(&self.auth_paths);
                let snapshot = credential::read_claude_credential_in(&self.env, &source).ok()?;
                Some((spec.materialize)(&snapshot).contents)
            });
            files.extend(written);
        }
        if definition.origin == crate::engine::agent::definition::AgentOrigin::FirstParty {
            let written = keychain::agent_keychain_files_in(&self.env, agent);
            files.extend(written.into_iter().map(|file| file.contents));
        }
        for file in &files {
            values.extend(redaction::login_values(file));
        }
        Ok(values)
    }

    /// Resolve credentials for the definition the launch admitted.
    pub fn resolve_agent_auth_for(
        &self,
        session: &Session,
        agent: &AgentName,
        definition: &crate::engine::agent::ResolvedAgent,
    ) -> Result<AgentCredentials, EngineError> {
        if definition.origin != crate::engine::agent::definition::AgentOrigin::FirstParty {
            return Ok(AgentCredentials::default());
        }
        match session.effective_config().auth_mode() {
            AgentAuthMode::Keychain => {
                if session.effective_config().auth_refresh().enabled {
                    if let Some(spec) = keychain::refreshable_spec_for(agent) {
                        // Refreshable, file-delivered credential (Claude on
                        // container-class runtimes). `env_vars` is emptied so the
                        // OAuth token cannot be emitted on the container path and
                        // mask the staged file; the discriminant flags file delivery
                        // to the agent engine, which builds the authoritative
                        // `RefreshableCredentialDelivery` from the staged file.
                        //
                        Ok(AgentCredentials {
                            env_vars: Vec::new(),
                            delivery: CredentialDelivery::File(
                                RefreshableCredentialDelivery::discriminant(agent, spec),
                            ),
                        })
                    } else {
                        self.agent_keychain_credentials(agent)
                    }
                } else {
                    // Kill switch: env delivery, no staged credential file and
                    // no monitor lease. The host `.credentials.json` is ALWAYS
                    // denylisted from the mount (INV-2), so a refreshable agent
                    // cannot rely on the file being present in the container —
                    // read the descriptor's cross-platform source and deliver
                    // the access token as an env var instead. On non-macOS this
                    // reads `~/.claude/.credentials.json`; on macOS the source is
                    // the keychain, matching the legacy env path exactly (HIGH-6).
                    self.refreshable_env_credentials(agent)
                }
            }
            AgentAuthMode::Passthrough | AgentAuthMode::None => Ok(AgentCredentials::default()),
        }
    }
}

/// Constant-time comparison of two hex digests.
///
/// Both are 64 hex characters from SHA-256 in every real call; the buffers are
/// padded to a common length anyway, so a caller that ever passes something
/// shorter compares in constant time rather than returning early on length.
pub(crate) fn constant_time_hex_eq(a: &str, b: &str) -> bool {
    use subtle::ConstantTimeEq;
    let a = a.as_bytes();
    let b = b.as_bytes();
    let len = a.len().max(b.len());
    let mut a_buf = vec![0u8; len];
    let mut b_buf = vec![0u8; len];
    a_buf[..a.len()].copy_from_slice(a);
    b_buf[..b.len()].copy_from_slice(b);
    bool::from(a_buf.ct_eq(&b_buf))
}

pub(crate) fn hex_encode(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        use std::fmt::Write as _;
        let _ = write!(out, "{b:02x}");
    }
    out
}

/// Generate a fresh API key: 32 random bytes as 64 lowercase hex characters.
pub(crate) fn generate_key() -> Result<ApiKey, EngineError> {
    let mut buf = [0u8; 32];
    SystemRandom::new()
        .fill(&mut buf)
        .map_err(|_| EngineError::Auth("failed to generate random bytes".into()))?;
    Ok(ApiKey(hex_encode(&buf)))
}

/// SHA-256 of a presented or minted key, lowercase hex. Keys are 256-bit
/// random values, so a fast unsalted digest is sufficient.
pub(crate) fn hash_key(key: &str) -> String {
    hex_encode(digest::digest(&digest::SHA256, key.as_bytes()).as_ref())
}
