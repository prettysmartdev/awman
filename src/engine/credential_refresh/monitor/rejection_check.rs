//! The rejection check: a bounded reread of a live execution's bound source
//! and, for an eligible first-party OAuth authority with awman as its refresh
//! owner, trigger (d) of `security.md` — one host check that bypasses only the
//! expiry threshold.
//!
//! Invariants, in the order the check enforces them:
//!
//! 1. **Authority comes from registration, never from the request.** The
//!    episode's UUID is resolved against the monitor's own registration and
//!    revalidated (owner enrollment, refresh enabled, OAuth + awman owner,
//!    unchanged source identity, live lease) on entry, after every wait and
//!    again immediately before delivery.
//! 2. **Same serialization as periodic and pre-step refresh.** The process
//!    refresh gate, then the cross-process source lock. A request that waited
//!    behind another host check coalesces (rereads, never pings again), and
//!    the shared per-authority backoff applies to every trigger.
//! 3. **Evidence, not activity.** Success is a successful post-read of the
//!    same source whose access token differs from a known baseline (the
//!    material every live lease last fully reflected, else this check's
//!    pre-read). Ping exit status, expiry, file metadata or a readable file
//!    prove nothing. No check here is a qualified authenticated check, so
//!    `Usable` is never returned.
//! 4. **Last-known-good survives failure.** Nothing is written unless the
//!    post-read proves a change; replacement secrets join each lease's
//!    redaction set before its write, and cancellation is checked before
//!    every write. The host child is killed and reaped before the source lock
//!    is released.

use std::sync::Arc;
use std::time::Duration;

use tokio_util::sync::CancellationToken;

use crate::data::auth_recovery::{AuthRecoveryReason, CredentialAuthorityId};
use crate::data::fs::auth_paths::AuthPathResolver;
use crate::data::session::AgentName;
use crate::engine::auth::credential::{
    CredentialFingerprint, CredentialReadError, CredentialSnapshot, HostCredentialSource,
    RefreshableCredentialSpec,
};
use crate::engine::auth::keychain::refreshable_spec_for;
use crate::engine::credential_refresh::authority::{lock_source_at, source_key};
use crate::engine::credential_refresh::rejection::{
    CheckedCredential, CredentialAuthMode, CredentialRefreshOwner, HostCheckResult,
    HostPingQualification, PostReadVerification, RecoveryDeliveryResult, RejectionCheckMode,
    RejectionCheckRequest, RejectionCheckResult, RejectionEligibility,
};
use crate::engine::ready::host_agent::PingRun;
use crate::engine::ready::LocalAgentPingResult;

use super::{
    secret_fingerprint, CheckedEntry, CredentialRefreshMonitor, RefreshOutcome, REMEDIATION,
    STAGED_WRITE_REMEDIATION,
};

/// Same budget as the periodic refresh's source lock.
const SOURCE_LOCK_BUDGET: Duration = Duration::from_secs(5);

/// The registration a check acts on. Carries no secret.
struct BoundAuthority {
    agent: AgentName,
    spec: &'static RefreshableCredentialSpec,
    source: HostCredentialSource,
    eligibility: RejectionEligibility,
}

/// What the request observed before waiting for the shared locks.
#[derive(Clone, Copy)]
struct EntryState {
    activity_seen: u64,
    delivered: Option<CredentialFingerprint>,
}

enum HostPlan {
    Ping,
    Skip(AuthRecoveryReason),
}

impl CredentialRefreshMonitor {
    /// Record the execution owner's eligibility proof for `authority`. The
    /// authority must already be registered by this monitor (its random
    /// UUID, wrapped); a nil or unknown authority is refused.
    pub fn enroll_rejection_checks(
        &self,
        authority: CredentialAuthorityId,
        eligibility: RejectionEligibility,
    ) -> Result<(), &'static str> {
        if authority.0.is_nil() {
            return Err("invalid_authority");
        }
        if !self
            .sources
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .contains_key(&authority.0)
        {
            return Err("unknown_authority");
        }
        self.rejection
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .insert(authority.0, eligibility);
        Ok(())
    }

    /// Withdraw eligibility and forget any verified snapshot for `authority`.
    pub fn withdraw_rejection_checks(&self, authority: CredentialAuthorityId) {
        self.rejection
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .remove(&authority.0);
        // Keep the revision counter across withdrawal/re-enrollment: an old
        // handle must never alias a later check's snapshot (ABA).
        if let Some(entry) = self
            .checked
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .get_mut(&authority.0)
        {
            entry.snapshot = None;
        }
    }

    /// Resolve a handle returned by [`Self::check_for_rejection`]. `None` for
    /// a stale revision, a foreign or withdrawn authority, or a binding that is
    /// no longer live. Never exposes a fingerprint. For the owner's delivery
    /// adapter only; the snapshot is the verified material itself.
    pub fn checked_snapshot(&self, handle: &CheckedCredential) -> Option<Arc<CredentialSnapshot>> {
        let authority = handle.authority_id.0;
        self.resolve_bound(authority).ok()?;
        let checked = self.checked.lock().unwrap_or_else(|p| p.into_inner());
        let entry = checked.get(&authority)?;
        if entry.revision != handle.revision {
            return None;
        }
        entry.snapshot.clone()
    }

    /// The rejection check (contract §A). Never fatal and never a restart.
    pub async fn check_for_rejection(
        self: &Arc<Self>,
        request: RejectionCheckRequest,
        cancel: &CancellationToken,
    ) -> RejectionCheckResult {
        // The operation owns the locks until child cleanup finishes, even if
        // its caller drops/aborts the waiting future. Dropping the waiter
        // cancels this child token; it never detaches an uncancelled check.
        struct CancelOnDrop(CancellationToken);
        impl Drop for CancelOnDrop {
            fn drop(&mut self) {
                self.0.cancel();
            }
        }
        let cancel = CancelOnDrop(cancel.child_token());
        let authority = request.episode.authority_id.0;
        let entry = EntryState {
            activity_seen: self.host_check_revision(authority),
            delivered: self.delivered_secret(authority),
        };
        let monitor = self.clone();
        let token = cancel.0.clone();
        tokio::spawn(async move { monitor.check_rejection_owned(request, entry, &token).await })
            .await
            .unwrap_or_else(|_| {
                RejectionCheckResult::refused(AuthRecoveryReason::BindingInvalidated)
            })
    }

    async fn check_rejection_owned(
        self: &Arc<Self>,
        request: RejectionCheckRequest,
        entry: EntryState,
        cancel: &CancellationToken,
    ) -> RejectionCheckResult {
        use crate::data::auth_recovery::AuthRecoveryReason as R;
        let authority = request.episode.authority_id.0;
        if cancel.is_cancelled() {
            return RejectionCheckResult::refused(R::BindingInvalidated);
        }
        if let Err(reason) = self.resolve_bound(authority) {
            return RejectionCheckResult::refused(reason);
        }
        // Snapshot before waiting: a host check started by anyone while this
        // request waits makes this request a coalesced reread.
        // The material the leases held when the block was reported. A request
        // that waits behind another check still judges change against it.
        let _gate = tokio::select! {
            biased;
            _ = cancel.cancelled() => {
                return RejectionCheckResult::refused(R::BindingInvalidated);
            }
            gate = self.refresh_gate.lock() => gate,
        };
        let bound = match self.resolve_bound(authority) {
            Ok(bound) => bound,
            Err(reason) => return RejectionCheckResult::refused(reason),
        };
        let lock = tokio::select! {
            biased;
            _ = cancel.cancelled() => {
                return RejectionCheckResult::refused(R::BindingInvalidated);
            }
            lock = lock_source_at(
                &self.lock_root,
                &bound.source,
                bound.spec.agent,
                SOURCE_LOCK_BUDGET,
            ) => lock,
        };
        let _source_lock = match lock {
            Ok(lock) => lock,
            Err("authority_lock_timeout") => {
                return RejectionCheckResult::refused(R::LockContended);
            }
            // No cross-process primitive, or an insecure lock root: the
            // operator must fix configuration; never a login prompt.
            Err(_) => return RejectionCheckResult::refused(R::Configuration),
        };
        // Waiting for the cross-process lock is an authority boundary too.
        // Enrollment, source identity or the last live lease may have changed.
        let bound = match self.resolve_bound(authority) {
            Ok(bound) => bound,
            Err(reason) => return RejectionCheckResult::refused(reason),
        };
        if cancel.is_cancelled() {
            return RejectionCheckResult::refused(R::BindingInvalidated);
        }
        self.check_locked(
            &bound,
            authority,
            &request.episode,
            request.mode,
            entry,
            cancel,
        )
        .await
    }

    async fn check_locked(
        self: &Arc<Self>,
        bound: &BoundAuthority,
        authority: uuid::Uuid,
        episode: &crate::data::auth_recovery::RecoveryEpisodeId,
        mode: RejectionCheckMode,
        entry: EntryState,
        cancel: &CancellationToken,
    ) -> RejectionCheckResult {
        use crate::data::auth_recovery::AuthRecoveryReason as R;
        let spec = bound.spec;
        let pre = read_bound_source(spec, &bound.source).await;
        let EntryState {
            activity_seen,
            delivered,
        } = entry;
        let pre_fp = pre.as_ref().ok().map(secret_fingerprint);
        // The rejected material is what the leases hold; without that, this
        // check's own pre-read. No baseline at all can never prove a change.
        let baseline = delivered.or(pre_fp);

        let plan = match mode {
            RejectionCheckMode::RereadOnly => HostPlan::Skip(R::HostCheckUnavailable),
            RejectionCheckMode::RefreshIfNeeded => {
                self.plan_host_check(bound, authority, &pre, pre_fp, delivered, activity_seen)
            }
        };
        let mut pinged = false;
        let (host_check, post) = match plan {
            HostPlan::Skip(reason) => (HostCheckResult::NotChecked(reason), pre),
            HostPlan::Ping => {
                if cancel.is_cancelled() {
                    return RejectionCheckResult::refused(R::BindingInvalidated);
                }
                let roots = self
                    .checkout_roots
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .clone();
                // Counted before dispatch so a concurrent request coalesces
                // and a cancelled ping still consumes backoff.
                self.note_host_check_activity(authority);
                pinged = true;
                let run = self
                    .host_agent
                    .clone()
                    .with_checkout_roots(roots)
                    .rejection_check(spec, cancel)
                    .await;
                // Wake coalescing logically even for a request that arrived
                // after dispatch had already advanced the activity revision.
                self.note_host_check_activity(authority);
                match run {
                    PingRun::Cancelled => {
                        self.record_host_failure(authority);
                        return RejectionCheckResult::refused(R::BindingInvalidated);
                    }
                    PingRun::Completed(result) => {
                        let host_check = match result {
                            // It ran. Neither exit status proves anything;
                            // only the post-read below decides.
                            LocalAgentPingResult::Ok { .. } | LocalAgentPingResult::Error => {
                                HostCheckResult::Checked
                            }
                            LocalAgentPingResult::NotInstalled
                            | LocalAgentPingResult::RefusedInsideCheckout
                            | LocalAgentPingResult::CouldNotRun
                            | LocalAgentPingResult::TimedOut => {
                                HostCheckResult::NotChecked(R::HostCheckUnavailable)
                            }
                        };
                        (host_check, read_bound_source(spec, &bound.source).await)
                    }
                }
            }
        };

        let post = match post {
            Ok(post) => post,
            Err(error) => {
                tracing::warn!(
                    agent = %bound.agent,
                    reason = %error,
                    "rejection check: bound source unreadable; keeping last-known-good"
                );
                if pinged {
                    self.record_status(
                        authority,
                        self.recorded_expiry(authority),
                        RefreshOutcome::Unavailable {
                            reason: error.clone(),
                        },
                        true,
                    );
                }
                let reason = match error {
                    CredentialReadError::Unsupported => R::Unsupported,
                    CredentialReadError::NotFound => R::LoginNeeded,
                    _ => R::SourceUnreadable,
                };
                return RejectionCheckResult {
                    verification: PostReadVerification::Unavailable(reason),
                    delivery: RecoveryDeliveryResult::NotAttempted,
                    host_check,
                };
            }
        };
        let post_fp = secret_fingerprint(&post);
        let external = {
            let mut episodes = self
                .rejection_baselines
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            if episodes.len() >= 128 && !episodes.contains_key(episode) {
                episodes.clear();
            }
            let activity = self
                .state
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .get(&authority)
                .map_or(0, |s| s.host_check_revision);
            let previous = episodes
                .entry(episode.clone())
                .or_insert((baseline.unwrap_or(post_fp), activity_seen));
            let external = mode == RejectionCheckMode::RereadOnly
                && previous.0 != post_fp
                && previous.1 == activity;
            *previous = (post_fp, activity);
            external
        };
        let host_check = if external {
            HostCheckResult::SourceChangedExternally
        } else {
            host_check
        };
        let changed = external || baseline.is_some_and(|baseline| baseline != post_fp);
        if !changed {
            if pinged {
                // A host check that changed nothing is a failure for the
                // shared backoff, exactly like a stale periodic refresh.
                self.record_status(
                    authority,
                    (spec.expiry)(&post),
                    RefreshOutcome::Stale {
                        remediation: REMEDIATION.to_string(),
                    },
                    true,
                );
            }
            return RejectionCheckResult {
                verification: PostReadVerification::Unchanged,
                delivery: RecoveryDeliveryResult::NotAttempted,
                host_check,
            };
        }

        // Changed. Revalidate before any irreversible write.
        if cancel.is_cancelled() {
            return RejectionCheckResult {
                verification: PostReadVerification::Unavailable(R::BindingInvalidated),
                delivery: RecoveryDeliveryResult::NotAttempted,
                host_check,
            };
        }
        if let Err(reason) = self.resolve_bound(authority) {
            return RejectionCheckResult {
                verification: PostReadVerification::Unavailable(reason),
                delivery: RecoveryDeliveryResult::NotAttempted,
                host_check,
            };
        }
        let file = (spec.materialize)(&post);
        // Adds the new secret to every affected lease's redaction set before
        // that lease's write or notification, and rechecks cancellation.
        let (written, failures) =
            self.rewrite_live_leases(authority, &bound.agent, &file, &post, Some(cancel));
        let delivery = match (written, failures) {
            (_, 0) => RecoveryDeliveryResult::Delivered,
            (0, _) => RecoveryDeliveryResult::Unavailable(R::DeliveryFailed),
            _ => RecoveryDeliveryResult::Uncertain,
        };
        // A managed sink may invalidate the owner binding while accepting a
        // write. Do not publish a reusable handle or advance the baseline.
        if cancel.is_cancelled() || !self.rejection_binding_valid(authority) {
            return RejectionCheckResult {
                verification: PostReadVerification::Unavailable(R::BindingInvalidated),
                delivery,
                host_check,
            };
        }
        let expiry = (spec.expiry)(&post);
        if failures == 0 {
            self.set_last_materialized(authority, CredentialFingerprint::of(&post));
            self.set_delivered_secret(authority, post_fp);
        }
        if mode == RejectionCheckMode::RefreshIfNeeded {
            let outcome = if failures == 0 {
                RefreshOutcome::Refreshed {
                    leases_written: written,
                }
            } else {
                RefreshOutcome::Stale {
                    remediation: STAGED_WRITE_REMEDIATION.to_string(),
                }
            };
            self.record_status(authority, expiry, outcome, failures > 0);
        }
        let handle = self.cache_checked(authority, post);
        RejectionCheckResult {
            verification: PostReadVerification::Changed(handle),
            delivery,
            host_check,
        }
    }

    /// Whether this trigger (d) request may run the host check. Every `Skip`
    /// still rereads, so a missing method never suppresses the others.
    fn plan_host_check(
        &self,
        bound: &BoundAuthority,
        authority: uuid::Uuid,
        pre: &Result<CredentialSnapshot, CredentialReadError>,
        pre_fp: Option<CredentialFingerprint>,
        delivered: Option<CredentialFingerprint>,
        activity_seen: u64,
    ) -> HostPlan {
        use crate::data::auth_recovery::AuthRecoveryReason as R;
        // The source already differs from what the leases hold: rereading is
        // the repair, and a ping would only spend the budget.
        if let (Some(pre_fp), Some(delivered)) = (pre_fp, delivered) {
            if pre_fp != delivered {
                return HostPlan::Skip(R::HostCheckUnavailable);
            }
        }
        if bound.eligibility.host_ping != HostPingQualification::NoToolsQualified {
            return HostPlan::Skip(R::MethodUnqualified);
        }
        // Duplicate reports never create a second ping or bypass backoff.
        if self.host_check_revision(authority) != activity_seen || self.in_backoff(authority) {
            return HostPlan::Skip(R::RateLimited);
        }
        if let Err(error) = pre {
            // Without a delivered baseline a repaired read proves nothing.
            if delivered.is_none() || !self.host_can_repair(bound, error) {
                return HostPlan::Skip(R::SourceUnreadable);
            }
        }
        // A successful pre-read of a profile file does not prove that the
        // fixed host ping will use that profile. It must target this source.
        if !self.host_uses_bound_source(bound) {
            return HostPlan::Skip(R::HostCheckUnavailable);
        }
        if self
            .checkout_roots
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .is_empty()
        {
            return HostPlan::Skip(R::HostCheckUnavailable);
        }
        HostPlan::Ping
    }

    /// A failed pre-read permits a host check only when the host agent itself
    /// maintains the bound source (its native store under the ping's HOME)
    /// and the failure is one its rewrite repairs (an unparseable payload).
    /// A missing credential needs a login; an OS/permission failure is not
    /// the agent's to fix; an explicit profile file is never the host's.
    fn host_can_repair(&self, bound: &BoundAuthority, error: &CredentialReadError) -> bool {
        if !matches!(error, CredentialReadError::Malformed) {
            return false;
        }
        self.host_uses_bound_source(bound)
    }

    fn host_uses_bound_source(&self, bound: &BoundAuthority) -> bool {
        let Some(home) = self.host_agent.home_dir() else {
            return false;
        };
        self.host_agent.uses_native_oauth_source()
            && (bound.spec.source)(&AuthPathResolver::at_home(home)) == bound.source
    }

    fn record_host_failure(&self, authority: uuid::Uuid) {
        self.record_status(
            authority,
            self.recorded_expiry(authority),
            RefreshOutcome::Stale {
                remediation: REMEDIATION.to_string(),
            },
            true,
        );
    }

    fn cache_checked(
        &self,
        authority: uuid::Uuid,
        snapshot: CredentialSnapshot,
    ) -> CheckedCredential {
        let mut checked = self.checked.lock().unwrap_or_else(|p| p.into_inner());
        let entry = checked.entry(authority).or_insert(CheckedEntry {
            revision: 0,
            snapshot: None,
        });
        entry.revision = entry.revision.saturating_add(1);
        entry.snapshot = Some(Arc::new(snapshot));
        CheckedCredential {
            authority_id: CredentialAuthorityId(authority),
            revision: entry.revision,
        }
    }

    pub(super) fn rejection_binding_valid(&self, authority: uuid::Uuid) -> bool {
        self.resolve_bound(authority).is_ok()
    }

    /// Resolve and revalidate a registered authority. Order matters only for
    /// which closed code is reported; every failure refuses the check.
    fn resolve_bound(&self, authority: uuid::Uuid) -> Result<BoundAuthority, AuthRecoveryReason> {
        use crate::data::auth_recovery::AuthRecoveryReason as R;
        if authority.is_nil() {
            return Err(R::BindingInvalidated);
        }
        let eligibility = self
            .rejection
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .get(&authority)
            .copied()
            .ok_or(R::MethodUnqualified)?;
        if !eligibility.refresh_enabled {
            return Err(R::RefreshDisabled);
        }
        match (eligibility.auth_mode, eligibility.refresh_owner) {
            (CredentialAuthMode::ApiKey, _) | (_, CredentialRefreshOwner::Caller) => {
                return Err(R::CallerOwned);
            }
            (_, CredentialRefreshOwner::Provider) => return Err(R::ProviderOwned),
            (CredentialAuthMode::OAuth, CredentialRefreshOwner::Awman) => {}
        }
        let (agent, binding) = self
            .sources
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .get(&authority)
            .cloned()
            .ok_or(R::BindingInvalidated)?;
        // No descriptor: this method is unavailable; others may still apply.
        let spec = refreshable_spec_for(&agent).ok_or(R::MethodUnqualified)?;
        let source = binding.source_for(spec);
        let key = source_key(&source, spec.agent);
        if self
            .authority_keys
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .get(&key)
            != Some(&authority)
        {
            return Err(R::BindingInvalidated);
        }
        if !self
            .registry
            .snapshot()
            .iter()
            .any(|lease| lease.authority == authority)
        {
            return Err(R::BindingInvalidated);
        }
        Ok(BoundAuthority {
            agent,
            spec,
            source,
            eligibility,
        })
    }
}

/// Keychain I/O uses the existing capped child owner on a blocking pool. The
/// source lock stays held through cleanup; cancellation cannot detach a reader
/// holding that lock or start a competing refresh. No agent is spawned here.
async fn read_bound_source(
    spec: &'static RefreshableCredentialSpec,
    source: &HostCredentialSource,
) -> Result<crate::engine::auth::credential::CredentialSnapshot, CredentialReadError> {
    let source = source.clone();
    tokio::task::spawn_blocking(move || (spec.read)(&source))
        .await
        .unwrap_or_else(|_| {
            Err(CredentialReadError::Unavailable(
                "source reader failed".into(),
            ))
        })
}
