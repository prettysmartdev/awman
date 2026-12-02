//! Live auth-recovery delivery and the internal same-task continuation
//! (WI 0077, contract §C). Layer 2, beside the admission it relies on.
//!
//! * [`classify_recovery_route`] maps the launch-selected credential route of
//!   an execution onto the only methods the capability inventory established
//!   from source. Everything else is `unsupported` with a closed reason.
//! * [`RecoveryCredentialRoute`] implementations deliver a verified handle on
//!   the already authorized route: the refresh monitor's staged leases
//!   ([`MonitorLeaseRoute`]) or a live-mounted provider-owned store that
//!   awman only observes ([`ProviderStoreWatch`]).
//! * [`ExecutionController::enroll_auth_recovery`] binds one execution's
//!   credential authority to that route. The returned enrollment yields the
//!   [`AuthRecoveryAdapter`] the coordinator calls, and a recording checker
//!   that tracks acquisition separately from delivery and consumption.
//! * The continuation is one fixed text through the execution's existing
//!   writer pump, admitted by [`AdmissionCell::check_recovery_continuation`]
//!   under the cell lock immediately before the engine write. It takes no
//!   input grant, creates no turn and is never retried after an uncertain
//!   write. `AgentExecution::try_inject_stdin` is never used.

use std::collections::{HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

use super::*;
use crate::command::automation::admission::RecoveryIngressRefusal;
use crate::data::auth_recovery::{
    AuthRecoveryNextAction, AuthRecoveryReason, CredentialAuthorityId, RecoveryEpisodeId,
};
use crate::data::config::agents::AgentAuthMode;
use crate::engine::agent::automation::PromptDelivery;
use crate::engine::agent_runtime::auth_recovery::{
    AuthRecoveryAdapter, RecoveryContinuationRequest, RecoveryContinuationResult,
    RecoveryDeliveryRequest, AUTH_RECOVERY_CONTINUATION,
};
use crate::engine::credential_refresh::rejection::{
    AuthRejectionRefresh, CheckedCredential, CredentialAuthMode, CredentialRefreshOwner,
    HostCheckResult, HostPingQualification, PostReadVerification, RecoveryDeliveryResult,
    RejectionCheckRequest, RejectionCheckResult, RejectionEligibility,
};
use crate::engine::credential_refresh::CredentialRefreshMonitor;

// ── Route classification (capability matrix) ────────────────────────────

/// The first-party definition (or a trusted custom one) that owns the
/// execution. Chosen by the owner from the resolved definition, never from
/// report content.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RecoveryAgent {
    Claude,
    Codex,
    OpenCode,
    OpenCodeV2,
    Cursor,
    Copilot,
    Cline,
    Antigravity,
    Custom,
}

impl RecoveryAgent {
    /// `first_party` is the definition's origin; a custom definition that
    /// reuses a first-party name is still custom.
    pub fn from_definition(name: &str, first_party: bool) -> Self {
        if !first_party {
            return Self::Custom;
        }
        match name {
            "claude" => Self::Claude,
            "codex" => Self::Codex,
            "opencode" => Self::OpenCode,
            "opencode-v2" => Self::OpenCodeV2,
            "cursor" => Self::Cursor,
            "copilot" => Self::Copilot,
            "cline" => Self::Cline,
            "antigravity" => Self::Antigravity,
            _ => Self::Custom,
        }
    }
}

/// The credential the launch actually selected, after precedence: a caller
/// key that outranks a subscription is `CallerEnv`, never the subscription.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SelectedCredential {
    /// Host OAuth read by awman and staged as a refresh-token-free file with a
    /// live monitor lease (container-class runtime, refresh enabled).
    StagedHostOauthFile,
    /// Host OAuth delivered through the process environment (refresh
    /// disabled, or a sandbox runtime): frozen in the running process.
    HostOauthEnv,
    /// A caller credential in the environment (`env()`, secret, `[auth].env`,
    /// worker `exec.secrets`).
    CallerEnv,
    /// A caller helper callback (`apiKeyHelper`, `auth.command`).
    CallerHelper,
    /// The host provider's own store, mounted read-write and live.
    LiveProviderStore,
    /// An execution-private store (profile seed, private session, staged
    /// per-session copy) that only an in-agent login can change.
    PrivateProviderStore,
    /// A one-shot, access-only host-read file with no lease (Antigravity).
    OneShotHostFile,
    /// awman selected nothing.
    NoneSelected,
}

/// Owner-resolved facts of one execution's credential route.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RecoveryRouteFacts {
    pub agent: RecoveryAgent,
    pub credential: SelectedCredential,
    pub auth_mode: AgentAuthMode,
    /// `agents.auth.refresh.enabled` from the owner-validated binding.
    pub refresh_enabled: bool,
    /// `agents.programStatus.enabled` for this execution.
    pub program_status_enabled: bool,
}

/// The autonomous method a route supports.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RecoveryMethod {
    /// Bound-source reread, eligible rejection check and the monitor's
    /// staged-lease delivery (Claude C1).
    MonitorLeases,
    /// Observe the live-mounted provider-owned store; awman writes nothing
    /// and never runs a host check (Codex X-1, OpenCode O-1, Cline L-1).
    ProviderStoreWatch,
    /// No autonomous method; the process stays paused with `unsupported`.
    None,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RecoveryRouteDisposition {
    pub method: RecoveryMethod,
    pub refresh_owner: CredentialRefreshOwner,
    pub auth_mode: CredentialAuthMode,
    /// Set exactly when `method` is `None`.
    pub unsupported: Option<AuthRecoveryReason>,
    /// The fixed next step for an evidenced login wait on this route.
    pub login_action: AuthRecoveryNextAction,
}

impl RecoveryRouteDisposition {
    /// The monitor enrollment for [`RecoveryMethod::MonitorLeases`] only.
    /// The host ping stays `Unproven`: no production path has shown that the
    /// effective ping arguments, settings, plugins and hooks cannot run tools.
    pub fn rejection_eligibility(&self, refresh_enabled: bool) -> Option<RejectionEligibility> {
        (self.method == RecoveryMethod::MonitorLeases).then_some(RejectionEligibility {
            refresh_enabled,
            refresh_owner: self.refresh_owner,
            auth_mode: self.auth_mode,
            host_ping: HostPingQualification::Unproven,
        })
    }
}

/// Map a route onto an evidenced method, or a justified unsupported reason.
/// Opt-outs win first; caller credentials are never replaced by a host
/// subscription; frozen environments have no in-place route.
pub fn classify_recovery_route(facts: &RecoveryRouteFacts) -> RecoveryRouteDisposition {
    use AuthRecoveryNextAction as A;
    use AuthRecoveryReason as R;
    use CredentialAuthMode::{ApiKey, OAuth};
    use CredentialRefreshOwner::{Awman, Caller, Provider};
    let none = |owner, mode, reason, action| RecoveryRouteDisposition {
        method: RecoveryMethod::None,
        refresh_owner: owner,
        auth_mode: mode,
        unsupported: Some(reason),
        login_action: action,
    };
    let (owner, mode) = match facts.credential {
        SelectedCredential::CallerEnv | SelectedCredential::CallerHelper => (Caller, ApiKey),
        SelectedCredential::StagedHostOauthFile
        | SelectedCredential::HostOauthEnv
        | SelectedCredential::OneShotHostFile => (Awman, OAuth),
        SelectedCredential::LiveProviderStore
        | SelectedCredential::PrivateProviderStore
        | SelectedCredential::NoneSelected => (Provider, OAuth),
    };
    if !facts.program_status_enabled {
        return none(owner, mode, R::ProgramStatusDisabled, A::ContinueManually);
    }
    if !facts.refresh_enabled {
        return none(owner, mode, R::RefreshDisabled, A::ContinueManually);
    }
    match facts.credential {
        // Caller-owned material: never a host check, never a substitute.
        SelectedCredential::CallerEnv | SelectedCredential::CallerHelper => {
            none(owner, mode, R::CallerOwned, A::UpdateCallerCredential)
        }
        // A changed host token cannot reach a frozen process environment.
        SelectedCredential::HostOauthEnv => {
            none(owner, mode, R::FrozenEnvironment, A::AuthenticateInAgent)
        }
        SelectedCredential::StagedHostOauthFile => {
            // Only Claude has a refresh descriptor and lease, and only when
            // awman injected host keychain material for a first-party agent.
            if facts.agent == RecoveryAgent::Claude && facts.auth_mode == AgentAuthMode::Keychain {
                RecoveryRouteDisposition {
                    method: RecoveryMethod::MonitorLeases,
                    refresh_owner: Awman,
                    auth_mode: OAuth,
                    unsupported: None,
                    login_action: A::AuthenticateOnOwnerHost,
                }
            } else {
                none(
                    owner,
                    mode,
                    R::MethodUnqualified,
                    A::AuthenticateOnOwnerHost,
                )
            }
        }
        // Antigravity: no descriptor and no lease; the file is never rewritten.
        SelectedCredential::OneShotHostFile => none(
            owner,
            mode,
            R::MethodUnqualified,
            A::AuthenticateOnOwnerHost,
        ),
        SelectedCredential::LiveProviderStore => match facts.agent {
            RecoveryAgent::Codex | RecoveryAgent::OpenCode | RecoveryAgent::Cline => {
                RecoveryRouteDisposition {
                    method: RecoveryMethod::ProviderStoreWatch,
                    refresh_owner: Provider,
                    auth_mode: OAuth,
                    unsupported: None,
                    login_action: A::AuthenticateOnOwnerHost,
                }
            }
            // Copilot: whether the usable token is file-backed is unqualified.
            _ => none(
                owner,
                mode,
                R::MethodUnqualified,
                A::AuthenticateOnOwnerHost,
            ),
        },
        SelectedCredential::PrivateProviderStore => {
            none(owner, mode, R::ProviderOwned, A::AuthenticateInAgent)
        }
        SelectedCredential::NoneSelected => {
            none(owner, mode, R::MethodUnqualified, A::ContinueManually)
        }
    }
}

// ── Credential routes ───────────────────────────────────────────────────

/// One execution's authorized credential delivery route. Implementations
/// resolve handles privately; no material or fingerprint crosses this trait.
#[async_trait::async_trait]
pub trait RecoveryCredentialRoute: Send + Sync {
    /// The handle is the current verified version of a live binding.
    fn resolve(&self, handle: &CheckedCredential) -> bool;
    /// A qualified authenticated check proved exactly this version usable.
    /// A changed or delivered version is not usable by itself.
    fn usable(&self, _handle: &CheckedCredential) -> bool {
        false
    }
    /// Deliver the verified version on the authorized route. `Delivered` is
    /// delivery only, never consumption or resumption.
    async fn deliver(
        &self,
        handle: &CheckedCredential,
        cancel: &CancellationToken,
    ) -> RecoveryDeliveryResult;
}

/// Claude C1: the monitor's staged leases. The monitor's rejection check is
/// the sole writer of those leases, under its refresh gate and source lock,
/// and always reports its own delivery; a second write from here could
/// regress a newer periodic rotation, so this route never writes.
pub struct MonitorLeaseRoute {
    monitor: Arc<CredentialRefreshMonitor>,
}

impl MonitorLeaseRoute {
    pub fn new(monitor: Arc<CredentialRefreshMonitor>) -> Arc<Self> {
        Arc::new(Self { monitor })
    }
}

#[async_trait::async_trait]
impl RecoveryCredentialRoute for MonitorLeaseRoute {
    fn resolve(&self, handle: &CheckedCredential) -> bool {
        self.monitor.checked_snapshot(handle).is_some()
    }
    async fn deliver(
        &self,
        handle: &CheckedCredential,
        _cancel: &CancellationToken,
    ) -> RecoveryDeliveryResult {
        if !self.resolve(handle) {
            return RecoveryDeliveryResult::Unavailable(AuthRecoveryReason::BindingInvalidated);
        }
        RecoveryDeliveryResult::Unavailable(AuthRecoveryReason::MethodUnqualified)
    }
}

/// A route with no autonomous delivery: every request reports its reason.
pub struct UnsupportedRoute(pub AuthRecoveryReason);

#[async_trait::async_trait]
impl RecoveryCredentialRoute for UnsupportedRoute {
    fn resolve(&self, _handle: &CheckedCredential) -> bool {
        false
    }
    async fn deliver(
        &self,
        _handle: &CheckedCredential,
        _cancel: &CancellationToken,
    ) -> RecoveryDeliveryResult {
        RecoveryDeliveryResult::Unavailable(self.0)
    }
}

/// Largest provider store file this watch reads.
const MAX_STORE_BYTES: u64 = 1024 * 1024;

/// Codex X-1, OpenCode O-1, Cline L-1: the host provider's own store, mounted
/// read-write and live. The provider is the only refresher; awman runs no
/// host check and writes nothing. It only notices that the bound files
/// changed (a keyed digest; no content, mtime or fingerprint is retained or
/// exposed) so the coordinator can wait for the agent to resume. A change is
/// never usability: no continuation follows from this route alone.
pub struct ProviderStoreWatch {
    authority: CredentialAuthorityId,
    files: Vec<BoundStoreFile>,
    key: ring::hmac::Key,
    state: Mutex<WatchState>,
}

struct WatchState {
    baseline: Option<StoreRead>,
    revision: u64,
    current: Option<u64>,
    withdrawn: bool,
}

enum StoreRead {
    Digest(ring::hmac::Tag),
    Missing,
    Unreadable,
}

impl ProviderStoreWatch {
    /// The store files of a live-mounted provider-owned route, under the
    /// host HOME the execution mounted. `None` for any other agent.
    pub fn store_files(agent: RecoveryAgent, home: &Path) -> Option<Vec<PathBuf>> {
        let relative: &[&str] = match agent {
            RecoveryAgent::Codex => &[".codex/auth.json"],
            RecoveryAgent::OpenCode => &[".local/share/opencode/auth.json"],
            RecoveryAgent::Cline => &[".cline/data/secrets.json"],
            _ => return None,
        };
        Some(relative.iter().map(|r| home.join(r)).collect())
    }

    /// Bind `authority` to the given store files and capture the launch
    /// baseline. An unreadable launch baseline leaves the watch unable to
    /// report a change until a later readable baseline exists.
    pub fn open(
        authority: CredentialAuthorityId,
        files: Vec<PathBuf>,
    ) -> Result<Arc<Self>, &'static str> {
        if authority.0.is_nil() {
            return Err("invalid_authority");
        }
        if files.is_empty() || files.iter().any(|f| !f.is_absolute()) {
            return Err("invalid_source");
        }
        let mut bytes = [0u8; 32];
        ring::rand::SecureRandom::fill(&ring::rand::SystemRandom::new(), &mut bytes)
            .map_err(|_| "credential_update_failed")?;
        let key = ring::hmac::Key::new(ring::hmac::HMAC_SHA256, &bytes);
        bytes.fill(0);
        let watch = Self {
            authority,
            files: files
                .into_iter()
                .map(BoundStoreFile::bind)
                .collect::<std::io::Result<_>>()
                .map_err(|_| "invalid_source")?,
            key,
            state: Mutex::new(WatchState {
                baseline: None,
                revision: 0,
                current: None,
                withdrawn: false,
            }),
        };
        let baseline = match read_store(&watch.files, &watch.key) {
            StoreRead::Unreadable => None,
            read => Some(read),
        };
        watch.lock().baseline = baseline;
        Ok(Arc::new(watch))
    }

    /// The execution ended: nothing resolves or reports a change any more.
    pub fn withdraw(&self) {
        let mut state = self.lock();
        state.withdrawn = true;
        state.current = None;
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, WatchState> {
        self.state.lock().unwrap_or_else(|p| p.into_inner())
    }

    fn refused(reason: AuthRecoveryReason) -> RejectionCheckResult {
        RejectionCheckResult::refused(reason)
    }
}

fn read_store(files: &[BoundStoreFile], key: &ring::hmac::Key) -> StoreRead {
    use std::io::Read;
    let mut ctx = ring::hmac::Context::with_key(key);
    let mut present = 0usize;
    for (index, path) in files.iter().enumerate() {
        ctx.update(&(index as u64).to_le_bytes());
        match path.open() {
            Ok(file) => {
                if !file.metadata().is_ok_and(|m| m.is_file()) {
                    return StoreRead::Unreadable;
                }
                let mut content = Vec::new();
                if file
                    .take(MAX_STORE_BYTES + 1)
                    .read_to_end(&mut content)
                    .is_err()
                    || content.len() as u64 > MAX_STORE_BYTES
                {
                    return StoreRead::Unreadable;
                }
                present += 1;
                ctx.update(&[1]);
                ctx.update(&(content.len() as u64).to_le_bytes());
                ctx.update(&content);
                content.fill(0);
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => ctx.update(&[0]),
            Err(_) => return StoreRead::Unreadable,
        }
    }
    if present == 0 {
        StoreRead::Missing
    } else {
        StoreRead::Digest(ctx.sign())
    }
}

#[async_trait::async_trait]
impl AuthRejectionRefresh for ProviderStoreWatch {
    /// Both modes are a cheap reread: a provider-owned source never gets a
    /// host check (`NotChecked(ProviderOwned)`).
    async fn check_for_rejection(
        &self,
        request: RejectionCheckRequest,
        cancel: &CancellationToken,
    ) -> RejectionCheckResult {
        use AuthRecoveryReason as R;
        if request.episode.authority_id != self.authority
            || self.lock().withdrawn
            || cancel.is_cancelled()
        {
            return Self::refused(R::BindingInvalidated);
        }
        let files = self.files.clone();
        let key = self.key.clone();
        let read = match tokio::task::spawn_blocking(move || read_store(&files, &key)).await {
            Ok(read) => read,
            Err(_) => return Self::refused(R::SourceUnreadable),
        };
        let not_checked = HostCheckResult::NotChecked(R::ProviderOwned);
        let unavailable = |reason| RejectionCheckResult {
            verification: PostReadVerification::Unavailable(reason),
            delivery: RecoveryDeliveryResult::NotAttempted,
            host_check: not_checked,
        };
        let mut state = self.lock();
        if state.withdrawn || cancel.is_cancelled() {
            return Self::refused(R::BindingInvalidated);
        }
        let tag = match read {
            // No provider login at all on the bound store: a host login is
            // needed. The last-known-good baseline is kept.
            StoreRead::Missing => {
                if state.baseline.is_none() {
                    state.baseline = Some(StoreRead::Missing);
                }
                return unavailable(R::LoginNeeded);
            }
            StoreRead::Unreadable => return unavailable(R::SourceUnreadable),
            StoreRead::Digest(tag) => tag,
        };
        let unchanged = RejectionCheckResult {
            verification: PostReadVerification::Unchanged,
            delivery: RecoveryDeliveryResult::NotAttempted,
            host_check: not_checked,
        };
        match &state.baseline {
            // A repaired read without a known baseline proves nothing.
            None => {
                state.baseline = Some(StoreRead::Digest(tag));
                return unchanged;
            }
            Some(StoreRead::Digest(baseline)) if baseline.as_ref() == tag.as_ref() => {
                return unchanged
            }
            Some(_) => {}
        }
        state.baseline = Some(StoreRead::Digest(tag));
        state.revision += 1;
        state.current = Some(state.revision);
        let handle = CheckedCredential {
            authority_id: self.authority,
            revision: state.revision,
        };
        RejectionCheckResult {
            verification: PostReadVerification::Changed(handle),
            // The live bind mount already carries the provider's change to
            // the guest; nothing further is written.
            delivery: RecoveryDeliveryResult::Delivered,
            host_check: HostCheckResult::SourceChangedExternally,
        }
    }
}

#[async_trait::async_trait]
impl RecoveryCredentialRoute for ProviderStoreWatch {
    fn resolve(&self, handle: &CheckedCredential) -> bool {
        let state = self.lock();
        handle.authority_id == self.authority
            && !state.withdrawn
            && state.current == Some(handle.revision)
    }
    async fn deliver(
        &self,
        handle: &CheckedCredential,
        cancel: &CancellationToken,
    ) -> RecoveryDeliveryResult {
        if cancel.is_cancelled() || !self.resolve(handle) {
            return RecoveryDeliveryResult::Unavailable(AuthRecoveryReason::BindingInvalidated);
        }
        RecoveryDeliveryResult::Delivered
    }
}

// ── Enrollment, ledger and recorded facts ───────────────────────────────

/// Whether a provider's root auth block is shown to leave its ordinary task
/// input active (not a login, device-code, permission or shell prompt).
/// `Unproven` is the default and the only value production supplies today.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ContinuationQualification {
    #[default]
    Unproven,
    AuthBlockAcceptsTaskInput,
}

/// Whether every writer into the agent passes this execution's admission
/// gate. An attach socket without the hub is an ungated writer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WriterBoundary {
    AllWritersGated,
    UngatedWriter,
}

pub struct AuthRecoveryEnrollmentRequest {
    pub execution_id: ExecutionId,
    pub authority_id: CredentialAuthorityId,
    pub route: Arc<dyn RecoveryCredentialRoute>,
    pub continuation: ContinuationQualification,
    pub writers: WriterBoundary,
}

/// What the continuation did in one episode.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ContinuationFact {
    #[default]
    NotWritten,
    Written,
    Uncertain,
}

/// Separate facts of one episode. Acquisition is a verified changed/usable
/// version; delivery is a write on the authorized route; consumption needs
/// qualified native evidence; resumption is the coordinator's projection.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct RecoveryFacts {
    pub acquired: Option<u64>,
    pub delivered: Option<u64>,
    pub consumed: Option<u64>,
    pub continuation: ContinuationFact,
}

/// Qualified native consumption evidence, generation-bound like
/// [`CredentialConsumption`]. No adapter in tree produces it yet; a file
/// replacement, mtime, ping or report is never this evidence.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RecoveryConsumption {
    TokenInstalled {
        stream_generation: u64,
    },
    RequestAuthenticated {
        stream_generation: u64,
        request_sequence: u64,
    },
}

/// Episodes whose facts are kept.
const KEPT_EPISODES: usize = 16;

#[derive(Default)]
struct Ledger {
    withdrawn: bool,
    /// Generations with a possibly written continuation: no later write.
    uncertain: HashSet<u64>,
    /// Episodes whose single continuation was written.
    continued: HashSet<uuid::Uuid>,
    facts: VecDeque<(uuid::Uuid, u64, RecoveryFacts)>,
    /// Receive stamp of each episode's delivery, for consumption ordering.
    delivered_at: Vec<(uuid::Uuid, u64)>,
}

impl Ledger {
    fn facts(&mut self, episode: &RecoveryEpisodeId) -> &mut RecoveryFacts {
        if let Some(i) = self
            .facts
            .iter()
            .position(|(id, _, _)| *id == episode.episode_id)
        {
            return &mut self.facts[i].2;
        }
        if self.facts.len() >= KEPT_EPISODES {
            if let Some((old, _, _)) = self.facts.pop_front() {
                self.delivered_at.retain(|(id, _)| *id != old);
            }
        }
        self.facts.push_back((
            episode.episode_id,
            episode.stream_generation,
            RecoveryFacts::default(),
        ));
        &mut self.facts.back_mut().expect("pushed").2
    }
}

pub(super) struct Enrollment {
    execution_id: ExecutionId,
    authority_id: CredentialAuthorityId,
    route: Arc<dyn RecoveryCredentialRoute>,
    continuation: ContinuationQualification,
    writers: WriterBoundary,
    ledger: Mutex<Ledger>,
}

impl Enrollment {
    fn ledger(&self) -> std::sync::MutexGuard<'_, Ledger> {
        self.ledger.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// The request names this enrollment's execution and authority.
    fn bound(
        &self,
        episode: &RecoveryEpisodeId,
        credential: &CheckedCredential,
    ) -> Result<(), AuthRecoveryReason> {
        if self.ledger().withdrawn
            || episode.execution_id != self.execution_id
            || episode.authority_id != self.authority_id
            || credential.authority_id != self.authority_id
            || credential.revision == 0
        {
            return Err(AuthRecoveryReason::BindingInvalidated);
        }
        Ok(())
    }
}

/// One execution's recovery enrollment. Dropping it withdraws the binding:
/// every later delivery or continuation reports `binding_invalidated`.
pub struct AuthRecoveryEnrollment {
    controller: Weak<ExecutionController>,
    inner: Arc<Enrollment>,
}

impl std::fmt::Debug for AuthRecoveryEnrollment {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AuthRecoveryEnrollment")
            .field("execution_id", &self.inner.execution_id)
            .finish_non_exhaustive()
    }
}

impl Drop for AuthRecoveryEnrollment {
    fn drop(&mut self) {
        self.inner.ledger().withdrawn = true;
        if let Some(controller) = self.controller.upgrade() {
            controller
                .recovery
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .remove(&self.inner.execution_id);
        }
    }
}

impl AuthRecoveryEnrollment {
    /// The coordinator's delivery/continuation port for this execution.
    pub fn adapter(&self) -> Arc<dyn AuthRecoveryAdapter> {
        Arc::new(ControllerRecoveryAdapter {
            controller: self.controller.clone(),
            enrollment: self.inner.clone(),
        })
    }

    /// Wrap the execution's checker so acquisition and checker-side delivery
    /// are recorded per episode. The wrapped checker decides nothing else.
    pub fn recording_checker(
        &self,
        checker: Arc<dyn AuthRejectionRefresh>,
    ) -> Arc<dyn AuthRejectionRefresh> {
        Arc::new(RecordingChecker {
            checker,
            enrollment: self.inner.clone(),
        })
    }

    pub fn facts(&self, episode: &RecoveryEpisodeId) -> Option<RecoveryFacts> {
        self.inner
            .ledger()
            .facts
            .iter()
            .find(|(id, _, _)| *id == episode.episode_id)
            .map(|(_, _, facts)| *facts)
    }

    /// Whether a possibly written continuation fences `generation`.
    pub fn generation_uncertain(&self, generation: u64) -> bool {
        self.inner.ledger().uncertain.contains(&generation)
    }

    /// Record qualified native consumption of the delivered version. Only
    /// after `Ok` may the owner call the coordinator's
    /// `record_credential_consumed`. Wrong episode, generation, version or an
    /// observation not after delivery is refused.
    pub fn record_consumption(
        &self,
        episode: &RecoveryEpisodeId,
        credential: CheckedCredential,
        evidence: RecoveryConsumption,
    ) -> Result<(), &'static str> {
        self.inner
            .bound(episode, &credential)
            .map_err(|_| "stale_execution")?;
        let (generation, after) = match evidence {
            RecoveryConsumption::TokenInstalled { stream_generation } => (stream_generation, None),
            RecoveryConsumption::RequestAuthenticated {
                stream_generation,
                request_sequence,
            } => (stream_generation, Some(request_sequence)),
        };
        if generation != episode.stream_generation {
            return Err("stale_execution");
        }
        let mut ledger = self.inner.ledger();
        let delivered_at = ledger
            .delivered_at
            .iter()
            .find(|(id, _)| *id == episode.episode_id)
            .map(|(_, at)| *at);
        let facts = ledger.facts(episode);
        if facts.delivered != Some(credential.revision) {
            return Err("stale_execution");
        }
        if let (Some(request), Some(at)) = (after, delivered_at) {
            if request <= at {
                return Err("agent_protocol_error");
            }
        }
        facts.consumed = Some(credential.revision);
        Ok(())
    }
}

/// Records acquisition and checker-side delivery; otherwise transparent.
struct RecordingChecker {
    checker: Arc<dyn AuthRejectionRefresh>,
    enrollment: Arc<Enrollment>,
}

#[async_trait::async_trait]
impl AuthRejectionRefresh for RecordingChecker {
    async fn check_for_rejection(
        &self,
        request: RejectionCheckRequest,
        cancel: &CancellationToken,
    ) -> RejectionCheckResult {
        let episode = request.episode.clone();
        let result = self.checker.check_for_rejection(request, cancel).await;
        if let PostReadVerification::Changed(handle) | PostReadVerification::Usable(handle) =
            result.verification
        {
            if self.enrollment.bound(&episode, &handle).is_ok() {
                let mut ledger = self.enrollment.ledger();
                ledger.facts(&episode).acquired = Some(handle.revision);
                if result.delivery == RecoveryDeliveryResult::Delivered {
                    ledger.facts(&episode).delivered = Some(handle.revision);
                    let at = crate::data::automation_observation::next_receive_sequence();
                    ledger
                        .delivered_at
                        .retain(|(id, _)| *id != episode.episode_id);
                    ledger.delivered_at.push((episode.episode_id, at));
                }
            }
        }
        result
    }
}

impl ExecutionController {
    /// Bind one live execution's credential authority to its authorized
    /// route. Called by the execution owner after it resolved the route with
    /// [`classify_recovery_route`]; an execution without a controller cell
    /// can enroll for delivery, but has no admission boundary for a
    /// continuation.
    pub fn enroll_auth_recovery(
        self: &Arc<Self>,
        request: AuthRecoveryEnrollmentRequest,
    ) -> Result<AuthRecoveryEnrollment, &'static str> {
        if request.authority_id.0.is_nil() {
            return Err("invalid_authority");
        }
        if self.cell(&request.execution_id).is_some_and(|cell| {
            cell.state
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .finished
        }) {
            return Err("stale_execution");
        }
        let mut entries = self.recovery.lock().unwrap_or_else(|p| p.into_inner());
        if entries.contains_key(&request.execution_id) {
            return Err("input_not_allowed");
        }
        let inner = Arc::new(Enrollment {
            execution_id: request.execution_id.clone(),
            authority_id: request.authority_id,
            route: request.route,
            continuation: request.continuation,
            writers: request.writers,
            ledger: Mutex::new(Ledger::default()),
        });
        entries.insert(request.execution_id, Arc::downgrade(&inner));
        Ok(AuthRecoveryEnrollment {
            controller: Arc::downgrade(self),
            inner,
        })
    }
}

// ── The adapter and the writer-ingress continuation ─────────────────────

/// Bound on waiting for the writer pump's decision. On expiry the request is
/// abandoned under the cell lock, so the pump refuses it with zero bytes.
const INGRESS_DECISION: Duration = Duration::from_secs(10);

struct ControllerRecoveryAdapter {
    controller: Weak<ExecutionController>,
    enrollment: Arc<Enrollment>,
}

/// One queued continuation, decided by the writer pump under the cell lock.
pub(super) struct RecoveryWrite {
    enrollment: Arc<Enrollment>,
    episode: RecoveryEpisodeId,
    credential: CheckedCredential,
    blocked_sequence: u64,
    cancel: CancellationToken,
    abandoned: Arc<AtomicBool>,
    bytes: Vec<u8>,
    reply: tokio::sync::oneshot::Sender<RecoveryContinuationResult>,
}

fn unavailable(reason: AuthRecoveryReason) -> RecoveryContinuationResult {
    RecoveryContinuationResult::Unavailable(reason)
}

/// Every continuation fence, under the cell lock. Called on request and
/// again by the pump immediately before the engine write.
fn recovery_ingress(
    cell: &Cell,
    state: &CellState,
    enrollment: &Enrollment,
    episode: &RecoveryEpisodeId,
    credential: &CheckedCredential,
    blocked_sequence: u64,
    cancel: &CancellationToken,
) -> Result<(), RecoveryContinuationResult> {
    use AuthRecoveryReason as R;
    if state.finished || state.cancelled || state.close_request.is_some() || state.persist_failed {
        return Err(unavailable(R::InputUnavailable));
    }
    if episode.execution_id != cell.execution_id || enrollment.execution_id != cell.execution_id {
        return Err(unavailable(R::BindingInvalidated));
    }
    enrollment.bound(episode, credential).map_err(unavailable)?;
    if cancel.is_cancelled() {
        return Err(unavailable(R::BindingInvalidated));
    }
    {
        let ledger = enrollment.ledger();
        if ledger.uncertain.contains(&episode.stream_generation) {
            return Err(unavailable(R::UncertainDelivery));
        }
        if ledger.continued.contains(&episode.episode_id) {
            // The episode's single continuation was already written.
            return Err(RecoveryContinuationResult::AlreadyResumed);
        }
    }
    if enrollment.writers == WriterBoundary::UngatedWriter
        || state.adapter.prompt_delivery() != PromptDelivery::BracketedPaste
    {
        return Err(unavailable(R::NoAdmissionBoundary));
    }
    if enrollment.continuation != ContinuationQualification::AuthBlockAcceptsTaskInput {
        return Err(unavailable(R::MethodUnqualified));
    }
    if !enrollment.route.resolve(credential) {
        return Err(unavailable(R::BindingInvalidated));
    }
    if !enrollment.route.usable(credential) {
        // A changed or delivered handle alone is not usability evidence.
        return Err(unavailable(R::MethodUnqualified));
    }
    if state.writer.is_none() {
        return Err(unavailable(R::InputUnavailable));
    }
    // Input ownership: never write while anyone holds input control, the
    // command's own bootstrap grant included. No grant is taken here.
    if state.bootstrap.is_some() {
        return Err(unavailable(R::InputControlHeld));
    }
    if let Some((id, hub)) = &state.terminal {
        match hub.upgrade() {
            Some(hub) if hub.input_holder_epoch(id).is_some() => {
                return Err(unavailable(R::InputControlHeld))
            }
            Some(_) => {}
            None => return Err(unavailable(R::InputUnavailable)),
        }
    }
    state
        .admission
        .check_recovery_continuation(episode.stream_generation, blocked_sequence)
        .map_err(|refusal| match refusal {
            RecoveryIngressRefusal::AlreadyResumed => RecoveryContinuationResult::AlreadyResumed,
            RecoveryIngressRefusal::InputUnavailable => unavailable(R::InputUnavailable),
            RecoveryIngressRefusal::ManualInputSinceBlock => unavailable(R::ManualInputSinceBlock),
            RecoveryIngressRefusal::PromptNotReady => unavailable(R::PromptNotReady),
            RecoveryIngressRefusal::NoAdmissionBoundary => unavailable(R::NoAdmissionBoundary),
            RecoveryIngressRefusal::StaleGeneration => unavailable(R::BindingInvalidated),
        })
}

/// The writer pump's decision for a queued continuation. Uncertainty is
/// recorded for the generation before the bytes reach the engine writer and
/// cleared only once the write is definite, all under the cell lock.
pub(super) fn recovery_write_locked(
    cell: &Arc<Cell>,
    state: &mut CellState,
    write: RecoveryWrite,
    engine: &EngineInput,
) {
    let RecoveryWrite {
        enrollment,
        episode,
        credential,
        blocked_sequence,
        cancel,
        abandoned,
        bytes,
        reply,
    } = write;
    if abandoned.load(Ordering::SeqCst) {
        let _ = reply.send(unavailable(AuthRecoveryReason::BindingInvalidated));
        return;
    }
    if let Err(refusal) = recovery_ingress(
        cell,
        state,
        &enrollment,
        &episode,
        &credential,
        blocked_sequence,
        &cancel,
    ) {
        let _ = reply.send(refusal);
        return;
    }
    let generation = episode.stream_generation;
    {
        let mut ledger = enrollment.ledger();
        ledger.uncertain.insert(generation);
        ledger.facts(&episode).continuation = ContinuationFact::Uncertain;
    }
    let effects = state.admission.recovery_continuation_written();
    apply_effects(cell, state, effects);
    let ok = !state.persist_failed && engine.send(bytes).is_ok();
    {
        let mut ledger = enrollment.ledger();
        // Definite either way: the engine channel took every byte, or none.
        if !ok {
            ledger.uncertain.remove(&generation);
        }
        if ok {
            ledger.continued.insert(episode.episode_id);
            ledger.facts(&episode).continuation = ContinuationFact::Uncertain;
        } else {
            ledger.facts(&episode).continuation = ContinuationFact::NotWritten;
        }
    }
    let _ = reply.send(if ok {
        RecoveryContinuationResult::Uncertain
    } else {
        unavailable(AuthRecoveryReason::InputUnavailable)
    });
}

#[async_trait::async_trait]
impl AuthRecoveryAdapter for ControllerRecoveryAdapter {
    async fn deliver(
        &self,
        request: RecoveryDeliveryRequest,
        cancel: &CancellationToken,
    ) -> RecoveryDeliveryResult {
        let enrollment = &self.enrollment;
        if let Err(reason) = enrollment.bound(&request.episode, &request.credential) {
            return RecoveryDeliveryResult::Unavailable(reason);
        }
        if cancel.is_cancelled() || !enrollment.route.resolve(&request.credential) {
            return RecoveryDeliveryResult::Unavailable(AuthRecoveryReason::BindingInvalidated);
        }
        enrollment.ledger().facts(&request.episode).acquired = Some(request.credential.revision);
        let result = enrollment.route.deliver(&request.credential, cancel).await;
        if result == RecoveryDeliveryResult::Delivered {
            let mut ledger = enrollment.ledger();
            ledger.facts(&request.episode).delivered = Some(request.credential.revision);
            let at = crate::data::automation_observation::next_receive_sequence();
            let id = request.episode.episode_id;
            ledger.delivered_at.retain(|(e, _)| *e != id);
            ledger.delivered_at.push((id, at));
        }
        result
    }

    async fn continue_task(
        &self,
        request: RecoveryContinuationRequest,
        cancel: &CancellationToken,
    ) -> RecoveryContinuationResult {
        let enrollment = self.enrollment.clone();
        let Some(controller) = self.controller.upgrade() else {
            return unavailable(AuthRecoveryReason::BindingInvalidated);
        };
        // Plain executions (no controller cell) have no owned single-writer
        // admission boundary: they cannot receive a continuation.
        let Some(cell) = controller.cell(&enrollment.execution_id) else {
            return unavailable(AuthRecoveryReason::NoAdmissionBoundary);
        };
        drop(controller);
        let (reply, mut decision) = tokio::sync::oneshot::channel();
        let abandoned = Arc::new(AtomicBool::new(false));
        {
            let state = cell.state.lock().unwrap_or_else(|p| p.into_inner());
            if let Err(refusal) = recovery_ingress(
                &cell,
                &state,
                &enrollment,
                &request.episode,
                &request.credential,
                request.blocked_sequence,
                cancel,
            ) {
                return refusal;
            }
            // Only the fixed text, through the provider's admitted encoding.
            let bytes = match state.adapter.encode_prompt(AUTH_RECOVERY_CONTINUATION) {
                Ok(encoded) => encoded.into_bytes(),
                Err(_) => return unavailable(AuthRecoveryReason::NoAdmissionBoundary),
            };
            let permit = match state.writer.as_ref().map(|w| w.clone().try_reserve_owned()) {
                Some(Ok(permit)) => permit,
                // Another whole operation is in the writer: not ready now.
                Some(Err(tokio::sync::mpsc::error::TrySendError::Full(_))) => {
                    return unavailable(AuthRecoveryReason::PromptNotReady)
                }
                _ => return unavailable(AuthRecoveryReason::InputUnavailable),
            };
            permit.send(PendingWrite::Recovery(RecoveryWrite {
                enrollment: enrollment.clone(),
                episode: request.episode.clone(),
                credential: request.credential,
                blocked_sequence: request.blocked_sequence,
                cancel: cancel.clone(),
                abandoned: abandoned.clone(),
                bytes,
                reply,
            }));
        }
        let decided = tokio::select! {
            result = &mut decision => Some(result.map_err(|_| ())),
            _ = cancel.cancelled() => None,
            _ = tokio::time::sleep(INGRESS_DECISION) => None,
        };
        let result = match decided {
            Some(result) => result,
            None => {
                // Abandon under the cell lock: the pump either decided
                // already, or will refuse with zero bytes.
                {
                    let _state = cell.state.lock().unwrap_or_else(|p| p.into_inner());
                    abandoned.store(true, Ordering::SeqCst);
                }
                match decision.try_recv() {
                    Ok(result) => Ok(result),
                    Err(tokio::sync::oneshot::error::TryRecvError::Empty) => {
                        return unavailable(if cancel.is_cancelled() {
                            AuthRecoveryReason::BindingInvalidated
                        } else {
                            AuthRecoveryReason::PromptNotReady
                        })
                    }
                    Err(tokio::sync::oneshot::error::TryRecvError::Closed) => Err(()),
                }
            }
        };
        match result {
            Ok(result) => result,
            // The decision was dropped. If a write had begun, its generation
            // carries the uncertainty marker; otherwise nothing was written.
            Err(_) => {
                if enrollment
                    .ledger()
                    .uncertain
                    .contains(&request.episode.stream_generation)
                {
                    RecoveryContinuationResult::Uncertain
                } else {
                    unavailable(AuthRecoveryReason::InputUnavailable)
                }
            }
        }
    }
}

/// Pin an existing parent directory, refusing links at every path component.
/// Missing parents are resolved with the same no-follow walk on a later read.
#[derive(Clone)]
struct BoundStoreFile {
    path: PathBuf,
    parent: Option<Arc<std::fs::File>>,
}
impl BoundStoreFile {
    fn bind(path: PathBuf) -> std::io::Result<Self> {
        let parent = match store_parent(&path) {
            Ok(parent) => Some(Arc::new(parent)),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
            Err(e) => return Err(e),
        };
        Ok(Self { path, parent })
    }
    #[cfg(unix)]
    fn open(&self) -> std::io::Result<std::fs::File> {
        use nix::{
            fcntl::{openat, OFlag},
            sys::stat::Mode,
        };
        let parent = match &self.parent {
            Some(p) => p.clone(),
            None => Arc::new(store_parent(&self.path)?),
        };
        let name = self
            .path
            .file_name()
            .ok_or(std::io::ErrorKind::InvalidInput)?;
        openat(
            parent.as_ref(),
            Path::new(name),
            OFlag::O_RDONLY | OFlag::O_CLOEXEC | OFlag::O_NOFOLLOW | OFlag::O_NONBLOCK,
            Mode::empty(),
        )
        .map(std::fs::File::from)
        .map_err(Into::into)
    }
    #[cfg(not(unix))]
    fn open(&self) -> std::io::Result<std::fs::File> {
        Err(std::io::ErrorKind::Unsupported.into())
    }
}
#[cfg(unix)]
fn store_parent(path: &Path) -> std::io::Result<std::fs::File> {
    use nix::{
        fcntl::{openat, OFlag},
        sys::stat::Mode,
    };
    let mut dir = std::fs::File::open("/")?;
    for component in path
        .parent()
        .ok_or(std::io::ErrorKind::InvalidInput)?
        .components()
    {
        let std::path::Component::Normal(name) = component else {
            continue;
        };
        dir = openat(
            &dir,
            Path::new(name),
            OFlag::O_RDONLY
                | OFlag::O_DIRECTORY
                | OFlag::O_CLOEXEC
                | OFlag::O_NOFOLLOW
                | OFlag::O_NONBLOCK,
            Mode::empty(),
        )
        .map(std::fs::File::from)?;
    }
    Ok(dir)
}
#[cfg(not(unix))]
fn store_parent(_: &Path) -> std::io::Result<std::fs::File> {
    Err(std::io::ErrorKind::Unsupported.into())
}

/// Production initialization (including the launch baseline) stays off the
/// async executor. The route cannot resolve a handle before initialization.
pub struct DeferredProviderStoreWatch {
    authority: CredentialAuthorityId,
    files: Vec<PathBuf>,
    watch: tokio::sync::OnceCell<Result<Arc<ProviderStoreWatch>, AuthRecoveryReason>>,
    withdrawn: AtomicBool,
}
impl DeferredProviderStoreWatch {
    pub fn start(authority: CredentialAuthorityId, files: Vec<PathBuf>) -> Arc<Self> {
        let result = Arc::new(Self {
            authority,
            files,
            watch: tokio::sync::OnceCell::new(),
            withdrawn: AtomicBool::new(false),
        });
        let init = result.clone();
        tokio::spawn(async move {
            let _ = init.initialized().await;
        });
        result
    }
    async fn initialized(&self) -> Result<Arc<ProviderStoreWatch>, AuthRecoveryReason> {
        self.watch
            .get_or_init(|| async {
                let authority = self.authority;
                let files = self.files.clone();
                tokio::task::spawn_blocking(move || ProviderStoreWatch::open(authority, files))
                    .await
                    .ok()
                    .and_then(Result::ok)
                    .ok_or(AuthRecoveryReason::SourceUnreadable)
            })
            .await
            .clone()
    }
    pub fn withdraw(&self) {
        self.withdrawn.store(true, Ordering::SeqCst);
        if let Some(Ok(watch)) = self.watch.get() {
            watch.withdraw();
        }
    }
}
#[async_trait::async_trait]
impl AuthRejectionRefresh for DeferredProviderStoreWatch {
    async fn check_for_rejection(
        &self,
        request: RejectionCheckRequest,
        cancel: &CancellationToken,
    ) -> RejectionCheckResult {
        let watch = tokio::select! {
            _ = cancel.cancelled() => return RejectionCheckResult::refused(AuthRecoveryReason::BindingInvalidated),
            result = self.initialized() => result,
        };
        if self.withdrawn.load(Ordering::SeqCst) {
            return RejectionCheckResult::refused(AuthRecoveryReason::BindingInvalidated);
        }
        match watch {
            Ok(watch) => watch.check_for_rejection(request, cancel).await,
            Err(reason) => RejectionCheckResult::refused(reason),
        }
    }
}
#[async_trait::async_trait]
impl RecoveryCredentialRoute for DeferredProviderStoreWatch {
    fn resolve(&self, credential: &CheckedCredential) -> bool {
        !self.withdrawn.load(Ordering::SeqCst)
            && self
                .watch
                .get()
                .is_some_and(|w| w.as_ref().is_ok_and(|w| w.resolve(credential)))
    }
    async fn deliver(
        &self,
        credential: &CheckedCredential,
        cancel: &CancellationToken,
    ) -> RecoveryDeliveryResult {
        if !cancel.is_cancelled() && self.resolve(credential) {
            RecoveryDeliveryResult::Delivered
        } else {
            RecoveryDeliveryResult::Unavailable(AuthRecoveryReason::BindingInvalidated)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn facts(agent: RecoveryAgent, credential: SelectedCredential) -> RecoveryRouteFacts {
        RecoveryRouteFacts {
            agent,
            credential,
            auth_mode: AgentAuthMode::Keychain,
            refresh_enabled: true,
            program_status_enabled: true,
        }
    }

    #[test]
    fn uncertain_generation_and_used_episode_fence_later_ingress() {
        let enrollment = Enrollment {
            execution_id: ExecutionId::new(),
            authority_id: CredentialAuthorityId(uuid::Uuid::new_v4()),
            route: Arc::new(UnsupportedRoute(AuthRecoveryReason::MethodUnqualified)),
            continuation: ContinuationQualification::AuthBlockAcceptsTaskInput,
            writers: WriterBoundary::AllWritersGated,
            ledger: Mutex::new(Ledger::default()),
        };
        let episode = |generation| RecoveryEpisodeId {
            episode_id: uuid::Uuid::new_v4(),
            execution_id: enrollment.execution_id.clone(),
            stream_generation: generation,
            authority_id: enrollment.authority_id,
            workflow_step: None,
        };
        let first = episode(1);
        enrollment.ledger().uncertain.insert(1);
        enrollment.ledger().facts(&first).continuation = ContinuationFact::Uncertain;
        // A new episode in the same generation is still fenced; another
        // generation is not, and facts stay per episode.
        let later = episode(1);
        assert!(enrollment
            .ledger()
            .uncertain
            .contains(&later.stream_generation));
        assert!(!enrollment.ledger().uncertain.contains(&2));
        assert_eq!(
            enrollment.ledger().facts(&later).continuation,
            ContinuationFact::NotWritten
        );
        // Facts are bounded.
        for _ in 0..(KEPT_EPISODES * 2) {
            enrollment.ledger().facts(&episode(3));
        }
        assert_eq!(enrollment.ledger().facts.len(), KEPT_EPISODES);
    }

    #[test]
    fn route_classification_keeps_precedence_and_opt_outs() {
        let c1 = classify_recovery_route(&facts(
            RecoveryAgent::Claude,
            SelectedCredential::StagedHostOauthFile,
        ));
        assert_eq!(c1.method, RecoveryMethod::MonitorLeases);
        assert_eq!(
            c1.rejection_eligibility(true).unwrap().host_ping,
            HostPingQualification::Unproven
        );
        // A caller key outranking the subscription is caller-owned.
        let key =
            classify_recovery_route(&facts(RecoveryAgent::Claude, SelectedCredential::CallerEnv));
        assert_eq!(key.unsupported, Some(AuthRecoveryReason::CallerOwned));
        assert!(key.rejection_eligibility(true).is_none());
        let mut disabled = facts(
            RecoveryAgent::Claude,
            SelectedCredential::StagedHostOauthFile,
        );
        disabled.refresh_enabled = false;
        assert_eq!(
            classify_recovery_route(&disabled).unsupported,
            Some(AuthRecoveryReason::RefreshDisabled)
        );
    }
}
