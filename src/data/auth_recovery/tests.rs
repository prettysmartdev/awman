use super::*;
use crate::data::config::{
    effective::process_binding::ProcessBinding, effective::ConfigLayers, env::EnvSnapshot,
    fields::FileKind, flags::FlagConfig, ConfigFile, EffectiveConfig,
};

fn episode() -> RecoveryEpisodeId {
    RecoveryEpisodeId {
        episode_id: uuid::Uuid::new_v4(),
        execution_id: ExecutionId::new(),
        stream_generation: 1,
        authority_id: CredentialAuthorityId(uuid::Uuid::new_v4()),
        workflow_step: Some(RecoveryWorkflowStep {
            step_index: 2,
            step_attempt: 1,
        }),
    }
}

fn progress(state: AuthRecoveryState, attempt_count: u32) -> AuthRecoveryProgress {
    AuthRecoveryProgress {
        state,
        attempt_count,
        reason: None,
        next_action: AuthRecoveryNextAction::Wait,
        outcome: None,
    }
}

#[test]
fn projection_separates_delivery_from_resumption_and_preserves_intervention() {
    let mut snapshot = AuthRecoverySnapshot::new(
        episode(),
        DEFAULT_ATTEMPT_BUDGET,
        progress(AuthRecoveryState::Checking, 1),
    )
    .unwrap();
    for state in [
        AuthRecoveryState::CredentialDelivered,
        AuthRecoveryState::ContinuationDelivered,
    ] {
        snapshot.advance(progress(state, 1)).unwrap();
        assert_eq!(snapshot.progress.outcome, None);
    }
    let mut waiting = progress(AuthRecoveryState::AwaitingUserAuth, 1);
    waiting.reason = Some(AuthRecoveryReason::LoginNeeded);
    waiting.next_action = AuthRecoveryNextAction::AuthenticateOnOwnerHost;
    waiting.outcome = Some(AuthRecoveryOutcome::ManualAuthRequired);
    snapshot.advance(waiting).unwrap();
    let mut resumed = progress(AuthRecoveryState::Resumed, 1);
    resumed.outcome = Some(AuthRecoveryOutcome::ResumedAfterUserAuth);
    resumed.next_action = AuthRecoveryNextAction::None;
    snapshot.advance(resumed).unwrap();
    assert_eq!(snapshot.revision, 5);
    assert_eq!(
        snapshot.progress.outcome,
        Some(AuthRecoveryOutcome::ResumedAfterUserAuth)
    );
    assert_eq!(
        snapshot.advance(progress(AuthRecoveryState::Checking, 1)),
        Err(RecoveryProjectionError::Terminal)
    );
    let json = serde_json::to_value(&snapshot).unwrap();
    assert_eq!(json["state"], "resumed");
    assert_eq!(json["outcome"], "resumed_after_user_auth");
    assert_eq!(
        serde_json::from_value::<AuthRecoverySnapshot>(json).unwrap(),
        snapshot
    );
}

#[test]
fn invalid_updates_are_atomic_and_do_not_spend_revisions() {
    let mut snapshot =
        AuthRecoverySnapshot::new(episode(), 3, progress(AuthRecoveryState::Checking, 2)).unwrap();
    let before = snapshot.clone();
    for count in [1, 4] {
        assert_eq!(
            snapshot.advance(progress(AuthRecoveryState::Checking, count)),
            Err(RecoveryProjectionError::AttemptCount)
        );
        assert_eq!(snapshot, before);
    }
    assert_eq!(
        snapshot.advance(progress(AuthRecoveryState::Resumed, 2)),
        Err(RecoveryProjectionError::Outcome)
    );
    let mut offline = progress(AuthRecoveryState::AwaitingUserAuth, 2);
    offline.reason = Some(AuthRecoveryReason::Offline);
    offline.next_action = AuthRecoveryNextAction::AuthenticateOnOwnerHost;
    offline.outcome = Some(AuthRecoveryOutcome::ManualAuthRequired);
    assert_eq!(
        snapshot.advance(offline),
        Err(RecoveryProjectionError::Outcome)
    );
    assert_eq!(snapshot, before);
    snapshot.revision = u64::MAX;
    assert_eq!(
        snapshot.advance(progress(AuthRecoveryState::Checking, 2)),
        Err(RecoveryProjectionError::RevisionExhausted)
    );
    assert_eq!(snapshot.revision, u64::MAX);
}

#[test]
fn exhaustion_and_transient_failures_do_not_imply_login_or_automatic_success() {
    for state in [
        AuthRecoveryState::AutomaticExhausted,
        AuthRecoveryState::Unsupported,
        AuthRecoveryState::Failed,
        AuthRecoveryState::Cancelled,
    ] {
        for reason in [
            AuthRecoveryReason::Offline,
            AuthRecoveryReason::RateLimited,
            AuthRecoveryReason::LockContended,
            AuthRecoveryReason::Configuration,
            AuthRecoveryReason::Unsupported,
            AuthRecoveryReason::UncertainDelivery,
        ] {
            let mut p = progress(state, 3);
            p.reason = Some(reason);
            let snapshot = AuthRecoverySnapshot::new(episode(), 3, p.clone()).unwrap();
            assert_eq!(snapshot.progress.outcome, None);
            p.outcome = Some(AuthRecoveryOutcome::ManualAuthRequired);
            assert_eq!(
                AuthRecoverySnapshot::new(episode(), 3, p),
                Err(RecoveryProjectionError::Outcome)
            );
        }
    }
}

#[test]
fn budget_identity_survives_new_episodes_generations_and_step_attempts() {
    let first = episode();
    let mut next = first.clone();
    next.episode_id = uuid::Uuid::new_v4();
    next.stream_generation += 1;
    next.workflow_step.as_mut().unwrap().step_attempt += 1;
    assert_ne!(first, next);
    assert_eq!(first.budget_key(), next.budget_key());
    next.authority_id = CredentialAuthorityId(uuid::Uuid::new_v4());
    assert_ne!(first.budget_key(), next.budget_key());
}

#[test]
fn state_spellings_and_structured_event_are_stable_and_contain_no_report_text() {
    let states = [
        (AuthRecoveryState::Checking, "checking"),
        (
            AuthRecoveryState::CredentialDelivered,
            "credential_delivered",
        ),
        (
            AuthRecoveryState::ContinuationDelivered,
            "continuation_delivered",
        ),
        (AuthRecoveryState::AwaitingUserAuth, "awaiting_user_auth"),
        (AuthRecoveryState::AutomaticExhausted, "automatic_exhausted"),
        (AuthRecoveryState::Unsupported, "unsupported"),
        (AuthRecoveryState::Resumed, "resumed"),
        (AuthRecoveryState::Failed, "failed"),
        (AuthRecoveryState::Cancelled, "cancelled"),
    ];
    for (state, spelling) in states {
        assert_eq!(serde_json::to_value(state).unwrap(), spelling);
        assert_eq!(
            serde_json::from_value::<AuthRecoveryState>(spelling.into()).unwrap(),
            state
        );
    }
    let snapshot =
        AuthRecoverySnapshot::new(episode(), 3, progress(AuthRecoveryState::Checking, 0)).unwrap();
    let payload = crate::data::execution_event::EventPayload::AuthRecovery {
        snapshot: Box::new(snapshot),
    };
    assert_eq!(payload.sse_event_type(), "auth_recovery");
    assert_eq!(payload.to_plain_text(), None);
    let json = serde_json::to_value(&payload).unwrap();
    assert_eq!(json["data"]["snapshot"]["state"], "checking");
    assert!(json["data"]["snapshot"].get("outcome").is_none());
    assert!(serde_json::from_value::<crate::data::execution_event::EventPayload>(json).is_ok());
}

fn config(global: serde_json::Value, repo: serde_json::Value) -> EffectiveConfig {
    EffectiveConfig::resolve(
        ConfigLayers {
            global: ConfigFile::from_value(global, FileKind::Global).unwrap(),
            repo: ConfigFile::from_value(repo, FileKind::Repo).unwrap(),
            ..Default::default()
        },
        FlagConfig::default(),
        EnvSnapshot::empty(),
    )
    .unwrap()
}

#[test]
fn budget_defaults_merges_validation_and_process_binding_follow_config_schema() {
    use serde_json::json;
    let defaults = EffectiveConfig::default();
    assert_eq!(defaults.auth_refresh().attempt_budget, 3);
    assert!(defaults.auth_recovery_enabled());
    let changed = config(
        json!({"agents":{"auth":{"refresh":{"attemptBudget":5,"enabled":false}}}}),
        json!({"agents":{"auth":{"refresh":{"attemptBudget":2}}}}),
    );
    assert_eq!(changed.auth_refresh().attempt_budget, 2);
    assert!(!changed.auth_recovery_enabled());
    let budget_only = config(
        json!({}),
        json!({"agents":{"auth":{"refresh":{"attemptBudget":2}}}}),
    );
    let bound = ProcessBinding::from_config(&defaults).unwrap();
    let requested = ProcessBinding::from_config(&budget_only).unwrap();
    assert_eq!(
        bound.difference(&requested).unwrap().key,
        "agents.auth.refresh.attemptBudget"
    );
    for bad in [json!(0), json!(-1), json!(1.5), json!(4294967296_u64)] {
        assert!(ConfigFile::from_value(
            json!({"agents":{"auth":{"refresh":{"attemptBudget":bad}}}}),
            FileKind::Repo,
        )
        .is_err());
    }
    let status_off = config(
        json!({}),
        json!({"agents":{"programStatus":{"enabled":false}}}),
    );
    assert!(!status_off.auth_recovery_enabled());
    assert!(status_off.auth_refresh().enabled);
    let emit_off = config(json!({}), json!({"tui":{"programStatus":{"emit":false}}}));
    assert!(emit_off.auth_recovery_enabled());
}
