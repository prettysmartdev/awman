//! engine::credential_refresh component tests (filled in by slice-layer1-engine).

#[cfg(unix)]
#[test]
fn helper_atomic_generations_are_single_open_and_refuse_links() {
    use awman::data::secret::SecretString;
    use awman::engine::credential_refresh::delivery::HelperDirectory;
    let sandbox = crate::support::sandbox(
        "engine::credential_refresh::helper_atomic_generations_are_single_open_and_refuse_links",
    );
    let root = sandbox.tmp().join("helper");
    awman::data::fs::private_files::create_private_dir(&root).unwrap();
    let directory = HelperDirectory::open(&root).unwrap();
    directory
        .stage(1, &SecretString::new("test-secret-old"))
        .unwrap();
    let old = std::fs::File::open(root.join("payload")).unwrap();
    directory
        .stage(2, &SecretString::new("test-secret-new"))
        .unwrap();
    use std::io::Read;
    let mut content = String::new();
    let mut old = old;
    old.read_to_string(&mut content).unwrap();
    assert_eq!(content, "1\ntest-secret-old");
    assert_eq!(
        std::fs::read_to_string(root.join("payload")).unwrap(),
        "2\ntest-secret-new"
    );
    std::fs::hard_link(root.join("payload"), root.join("alias")).unwrap();
    assert!(directory
        .stage(3, &SecretString::new("test-secret-third"))
        .is_err());
    std::fs::remove_file(root.join("alias")).unwrap();
    std::fs::remove_file(root.join("payload")).unwrap();
    std::os::unix::fs::symlink(root.join("elsewhere"), root.join("payload")).unwrap();
    assert!(directory
        .stage(4, &SecretString::new("test-secret-fourth"))
        .is_err());
    assert!(directory
        .stage(0, &SecretString::new("test-secret-zero"))
        .is_err());
    assert!(directory
        .stage(5, &SecretString::new("test-secret-newline\n"))
        .is_err());
    sandbox.finish();
}
#[cfg(unix)]
#[tokio::test]
async fn same_agent_authorities_notify_matching_leases_and_never_rewrite_managed_files() {
    use awman::data::{fs::AuthPathResolver, session::AgentName};
    use awman::engine::{
        auth::{
            credential::{CredentialBinding, CredentialFingerprint},
            RefreshableCredentialDelivery,
        },
        credential_refresh::{lease::SourceSink, CredentialRefreshMonitor, MonitorConfig},
    };
    use std::{
        sync::{Arc, Mutex},
        time::Duration,
    };
    let sandbox=crate::support::sandbox("engine::credential_refresh::same_agent_authorities_notify_matching_leases_and_never_rewrite_managed_files");
    let resolver = AuthPathResolver::at_home(sandbox.home().to_path_buf());
    let a = sandbox.tmp().join("source-a");
    let b = sandbox.tmp().join("source-b");
    std::fs::write(
        &a,
        r#"{"claudeAiOauth":{"accessToken":"test-secret-a","expiresAt":4102444800000}}"#,
    )
    .unwrap();
    std::fs::write(
        &b,
        r#"{"claudeAiOauth":{"accessToken":"test-secret-b","expiresAt":4102444800000}}"#,
    )
    .unwrap();
    let binding_a = CredentialBinding::to_file(resolver.clone(), &a);
    let binding_b = CredentialBinding::to_file(resolver.clone(), &b);
    let monitor = CredentialRefreshMonitor::with_binding_in(
        MonitorConfig {
            tick_interval: Duration::from_secs(60),
            ..Default::default()
        },
        binding_a.clone(),
        &crate::support::env_snapshot(&sandbox),
    );
    let received = Arc::new(Mutex::new(Vec::<String>::new()));
    let delivery = RefreshableCredentialDelivery {
        agent: AgentName::new("claude").unwrap(),
        spec_agent: "claude",
        credential_env_key: "CLAUDE_CODE_OAUTH_TOKEN",
        staged_path: sandbox.tmp().join("not-written"),
        staged_root: sandbox.tmp().to_path_buf(),
        initial_fingerprint: CredentialFingerprint::zeroed(),
    };
    let db = std::sync::Arc::new(
        awman::data::fs::api_db::SqliteSessionStore::open(&sandbox.tmp().join("authorities.db"))
            .unwrap(),
    );
    let store = awman::data::automation_store::AutomationStore::open(db).unwrap();
    let authority_a = store
        .credential_authority(
            "fixture-owner",
            &awman::engine::credential_refresh::authority::source_key(
                &awman::engine::auth::credential::HostCredentialSource::HostFile {
                    path: a.clone(),
                },
                "claude",
            ),
            "source-a",
        )
        .unwrap();
    let authority_b = store
        .credential_authority(
            "fixture-owner",
            &awman::engine::credential_refresh::authority::source_key(
                &awman::engine::auth::credential::HostCredentialSource::HostFile {
                    path: b.clone(),
                },
                "claude",
            ),
            "source-b",
        )
        .unwrap();
    let out = received.clone();
    let lease_a = monitor
        .register_managed(
            &delivery,
            "a",
            binding_a.clone(),
            authority_a,
            SourceSink(Arc::new(move |s| {
                out.lock().unwrap().push(s.secret.expose().to_owned());
                true
            })),
        )
        .unwrap();
    let out = received.clone();
    let lease_b = monitor
        .register_managed(
            &delivery,
            "b",
            binding_b.clone(),
            authority_b,
            SourceSink(Arc::new(move |s| {
                out.lock().unwrap().push(s.secret.expose().to_owned());
                true
            })),
        )
        .unwrap();
    monitor
        .refresh_bound(&delivery.agent, binding_a, Duration::from_secs(2))
        .await;
    monitor
        .refresh_bound(&delivery.agent, binding_b, Duration::from_secs(2))
        .await;
    let ids: Vec<_> = monitor
        .status()
        .into_iter()
        .map(|s| s.authority_id)
        .collect();
    assert!(ids.contains(&authority_a) && ids.contains(&authority_b));
    assert!(monitor
        .register_managed(
            &delivery,
            "conflict",
            awman::engine::auth::credential::CredentialBinding::to_file(resolver.clone(), &a),
            authority_b,
            SourceSink(Arc::new(|_| true))
        )
        .is_err());
    let values = received.lock().unwrap().clone();
    assert!(values.contains(&"test-secret-a".into()));
    assert!(values.contains(&"test-secret-b".into()));
    assert_eq!(values.len(), 2);
    assert!(!delivery.staged_path.exists());
    let status = format!("{:?}", monitor.status());
    assert!(!status.contains("test-secret"));
    assert!(!status.contains("fingerprint"));
    drop((lease_a, lease_b, monitor));
    sandbox.finish();
}
#[test]
fn antigravity_access_only_payload_discards_operator_refresh_grant_and_debug_bytes() {
    use awman::engine::auth::keychain::{access_only_antigravity, AgentSecretFile};
    let raw=br#"{"token":{"access_token":"test-secret-access","refresh_token":"test-secret-refresh","token_type":"Bearer","expiry":"2030-01-01T00:00:00Z"},"auth_method":"consumer","private":"test-secret-extra"}"#;
    let contents = access_only_antigravity(raw).unwrap();
    let text = String::from_utf8(contents.clone()).unwrap();
    assert!(text.contains("test-secret-access"));
    assert!(!text.contains("refresh"));
    assert!(!text.contains("test-secret-extra"));
    let file = AgentSecretFile {
        relative_path: "payload".into(),
        contents,
        mode: 0o600,
    };
    assert!(!format!("{file:?}").contains("test-secret"));
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn authority_lock_serializes_owned_processes_across_data_homes() {
    use awman::engine::{
        auth::credential::HostCredentialSource,
        credential_refresh::authority::{lock_source_at, source_key},
    };
    use std::time::Duration;
    let sandbox = crate::support::sandbox(
        "engine::credential_refresh::authority_lock_serializes_owned_processes_across_data_homes",
    );
    let source = HostCredentialSource::HostFile {
        path: sandbox.tmp().join("private-source"),
    };
    let root = sandbox.tmp().join("locks");
    let lock = lock_source_at(&root, &source, "claude", Duration::from_secs(1))
        .await
        .unwrap();
    drop(lock);
    let key = source_key(&source, "claude");
    let path = root.join(key);
    let mut process=sandbox.command("/bin/sh").args(["-c","set -eu; exec 9<>\"$1\"; /usr/bin/flock -x 9; printf 'locked\\n'; IFS= read -r release","authority-holder"]).arg(&path).stdin(awman_test_support::Stdin::Piped).ready(awman_test_support::Ready::StdoutLine("locked".into())).spawn();
    assert!(lock_source_at(&root, &source, "claude", Duration::ZERO)
        .await
        .is_err());
    process.stdin().write_all(b"release\n").unwrap();
    assert_eq!(
        process.wait(Duration::from_secs(1)),
        awman_test_support::Exit::Code(0)
    );
    let root = sandbox.tmp().join("locks");
    let lock = lock_source_at(&root, &source, "claude", Duration::from_secs(1))
        .await
        .unwrap();
    drop(lock);
    std::fs::remove_file(path).unwrap();
    sandbox.finish();
}

#[tokio::test]
async fn legacy_file_refresh_registers_new_tokens_with_the_launch_redactor() {
    use awman::data::{fs::AuthPathResolver, session::AgentName};
    use awman::engine::{
        auth::{
            credential::{CredentialBinding, CredentialFingerprint},
            redaction::RedactionSet,
            RefreshableCredentialDelivery,
        },
        credential_refresh::{CredentialLeaseFactory, CredentialRefreshMonitor, MonitorConfig},
    };
    use std::time::Duration;
    let sandbox=crate::support::sandbox("engine::credential_refresh::legacy_file_refresh_registers_new_tokens_with_the_launch_redactor");
    let source = sandbox.tmp().join("source");
    let root = sandbox.tmp().join("staged");
    awman::data::fs::private_files::create_private_dir(&root).unwrap();
    std::fs::write(
        &source,
        r#"{"claudeAiOauth":{"accessToken":"test-secret-new-legacy","expiresAt":4102444800000}}"#,
    )
    .unwrap();
    let path = root.join(".credentials.json");
    std::fs::write(&path, b"old credential").unwrap();
    let binding = CredentialBinding::to_file(AuthPathResolver::at_home(sandbox.home()), &source);
    let monitor = CredentialRefreshMonitor::with_binding_in(
        MonitorConfig {
            tick_interval: Duration::from_secs(60),
            ..Default::default()
        },
        binding.clone(),
        &crate::support::env_snapshot(&sandbox),
    );
    let delivery = RefreshableCredentialDelivery {
        agent: AgentName::new("claude").unwrap(),
        spec_agent: "claude",
        credential_env_key: "CLAUDE_CODE_OAUTH_TOKEN",
        staged_path: path.clone(),
        staged_root: root,
        initial_fingerprint: CredentialFingerprint::zeroed(),
    };
    let redaction = RedactionSet::new();
    let lease = monitor.register_redacted_lease(&delivery, "legacy-private", redaction.clone());
    monitor
        .refresh_bound(&delivery.agent, binding, Duration::from_secs(2))
        .await;
    assert!(std::fs::read_to_string(path)
        .unwrap()
        .contains("test-secret-new-legacy"));
    assert_eq!(redaction.redact("test-secret-new-legacy"), "***");
    drop((lease, monitor));
    sandbox.finish();
}

#[test]
fn refused_redaction_bundle_preserves_confirmed_output() {
    use awman::engine::auth::{credential::SecretString, redaction::RedactionSet};
    let sandbox = crate::support::sandbox(
        "engine::credential_refresh::refused_redaction_bundle_preserves_confirmed_output",
    );
    let redaction = RedactionSet::new();
    redaction.add(SecretString::new("test-secret-kept"));
    assert!(redaction
        .try_add_many([SecretString::new("x".repeat(RedactionSet::MAX_BYTES))])
        .is_err());
    assert!(!redaction.is_retired());
    assert_eq!(
        redaction.redact("test-secret-kept normal output"),
        "*** normal output"
    );
    sandbox.finish();
}

#[cfg(unix)]
#[test]
fn helper_retirement_cleans_payload_temporary_files_and_blocks_late_writes() {
    use awman::{
        data::{fs::private_files::create_private_dir, secret::SecretString},
        engine::credential_refresh::delivery::HelperDirectory,
    };
    let sandbox = crate::support::sandbox("engine::credential_refresh::helper_retirement_cleans_payload_temporary_files_and_blocks_late_writes");
    let root = sandbox.tmp().join("helper");
    create_private_dir(&root).unwrap();
    std::fs::write(root.join("payload"), "test-secret-crash-left").unwrap();
    std::fs::write(root.join(".generation-crash-left"), "test-secret-partial").unwrap();
    let directory = HelperDirectory::open(&root).unwrap();
    assert!(!root.join("payload").exists());
    assert!(!root.join(".generation-crash-left").exists());
    directory
        .stage(2, &SecretString::new("test-secret-retire"))
        .unwrap();
    std::fs::write(root.join(".generation-orphan"), "test-secret-partial").unwrap();
    directory.retire().unwrap();
    assert!(!root.join("payload").exists());
    assert!(!root.join(".generation-orphan").exists());
    assert!(directory
        .stage(3, &SecretString::new("test-secret-late"))
        .is_err());
    directory.retire().unwrap();
    drop(directory);
    let directory = HelperDirectory::open(&root).unwrap();
    directory
        .stage(4, &SecretString::new("test-secret-drop"))
        .unwrap();
    drop(directory);
    assert!(!root.join("payload").exists());
    sandbox.finish();
}

#[cfg(unix)]
#[test]
fn authority_identity_survives_missing_files_and_keychain_accounts_stay_distinct() {
    use awman::engine::{
        auth::credential::HostCredentialSource, credential_refresh::authority::source_key,
    };
    let sandbox = crate::support::sandbox("engine::credential_refresh::authority_identity_survives_missing_files_and_keychain_accounts_stay_distinct");
    let real = sandbox.tmp().join("real");
    std::fs::create_dir(&real).unwrap();
    let alias = sandbox.tmp().join("alias");
    std::os::unix::fs::symlink(&real, &alias).unwrap();
    let source = HostCredentialSource::HostFile {
        path: alias.join("credential"),
    };
    let absent = source_key(&source, "claude");
    std::fs::write(real.join("credential"), "test-secret").unwrap();
    assert_eq!(source_key(&source, "claude"), absent);
    std::fs::remove_file(real.join("credential")).unwrap();
    assert_eq!(source_key(&source, "claude"), absent);
    assert_ne!(
        source_key(
            &HostCredentialSource::MacosKeychain {
                service: "service",
                account: Some("a")
            },
            "claude"
        ),
        source_key(
            &HostCredentialSource::MacosKeychain {
                service: "service",
                account: Some("b")
            },
            "claude"
        )
    );
    sandbox.finish();
}

#[cfg(unix)]
#[tokio::test]
async fn authority_lock_uses_private_runtime_root_and_reports_insecure_root_remediation() {
    use awman::{
        data::{config::env::EnvSnapshot, fs::private_files::create_private_dir},
        engine::{
            auth::credential::HostCredentialSource,
            credential_refresh::authority::{lock_root, lock_source_at},
        },
    };
    let sandbox = crate::support::sandbox("engine::credential_refresh::authority_lock_uses_private_runtime_root_and_reports_insecure_root_remediation");
    let runtime = sandbox.tmp().join("runtime");
    create_private_dir(&runtime).unwrap();
    let env = EnvSnapshot::from_full_env(std::collections::BTreeMap::from([(
        "XDG_RUNTIME_DIR".into(),
        runtime.to_str().unwrap().to_owned(),
    )]));
    assert_eq!(
        lock_root(&env, &sandbox.home()),
        runtime.join("awman-credential-authorities")
    );
    let insecure = runtime.join("awman-credential-authorities");
    std::fs::create_dir(&insecure).unwrap();
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(&insecure, std::fs::Permissions::from_mode(0o777)).unwrap();
    let source = HostCredentialSource::HostFile {
        path: sandbox.tmp().join("source"),
    };
    assert_eq!(
        lock_source_at(&insecure, &source, "claude", std::time::Duration::ZERO)
            .await
            .unwrap_err(),
        "authority_lock_root_refused_remove_foreign_or_insecure_directory"
    );
    use awman::engine::{
        auth::credential::{CredentialBinding, CredentialReadError},
        credential_refresh::{CredentialRefreshMonitor, MonitorConfig, RefreshOutcome},
    };
    let binding = CredentialBinding::to_file(
        awman::data::fs::AuthPathResolver::at_home(sandbox.home()),
        sandbox.tmp().join("source"),
    );
    let monitor =
        CredentialRefreshMonitor::with_binding_in(MonitorConfig::default(), binding.clone(), &env);
    let outcome = monitor
        .refresh_bound(
            &awman::data::session::AgentName::new("claude").unwrap(),
            binding,
            std::time::Duration::from_secs(1),
        )
        .await;
    assert!(
        matches!(&outcome, RefreshOutcome::Unavailable { reason: CredentialReadError::Unavailable(reason) } if reason.contains("remove_foreign_or_insecure_directory"))
    );
    assert_eq!(monitor.status()[0].last_outcome, Some(outcome));
    assert_eq!(monitor.status()[0].consecutive_failures, 1);
    sandbox.finish();
}

#[cfg(windows)]
#[test]
fn managed_windows_enrollment_refuses_the_legacy_locking_exception() {
    use awman::{
        data::{fs::AuthPathResolver, session::AgentName},
        engine::{
            auth::{
                credential::{CredentialBinding, CredentialFingerprint},
                RefreshableCredentialDelivery,
            },
            credential_refresh::{lease::SourceSink, CredentialRefreshMonitor, MonitorConfig},
        },
    };
    let sandbox = crate::support::sandbox("engine::credential_refresh::managed_windows_enrollment_refuses_the_legacy_locking_exception");
    let binding = CredentialBinding::to_file(
        AuthPathResolver::at_home(sandbox.home()),
        sandbox.tmp().join("source"),
    );
    let monitor = CredentialRefreshMonitor::with_binding_in(
        MonitorConfig::default(),
        binding.clone(),
        &crate::support::env_snapshot(&sandbox),
    );
    let delivery = RefreshableCredentialDelivery {
        agent: AgentName::new("claude").unwrap(),
        spec_agent: "claude",
        credential_env_key: "CLAUDE_CODE_OAUTH_TOKEN",
        staged_path: sandbox.tmp().join("staged"),
        staged_root: sandbox.tmp(),
        initial_fingerprint: CredentialFingerprint::zeroed(),
    };
    let result = monitor.register_managed(
        &delivery,
        "fixture",
        binding,
        uuid::Uuid::new_v4(),
        SourceSink(std::sync::Arc::new(|_| panic!("unlocked managed callback"))),
    );
    assert!(matches!(result, Err("safe_authority_lock_unavailable")));
    sandbox.finish();
}

/// The workflow's pre-step and post-exit paths both call refresh_now; the
/// background loop reaches the same pinger only while a lease is live.
#[cfg(unix)]
#[tokio::test]
async fn synchronous_refresh_and_live_tick_use_only_installed_snapshot_programs() {
    use awman::data::{fs::AuthPathResolver, session::AgentName};
    use awman::engine::{
        auth::{
            credential::{CredentialBinding, CredentialFingerprint},
            RefreshableCredentialDelivery,
        },
        credential_refresh::{CredentialRefreshMonitor, MonitorConfig, RefreshOutcome},
    };
    use std::time::Duration;
    let sandbox = crate::support::sandbox(
        "engine::credential_refresh::synchronous_refresh_and_live_tick_use_only_installed_snapshot_programs",
    );
    let fake = sandbox.install_fake(crate::support::fake_cli_exe(), "claude");
    fake.on(&[]).stdout("hello\n");
    let local = sandbox.work().join("bin");
    std::fs::create_dir_all(&local).unwrap();
    awman_test_support::exe::install_as(fake.exe(), &local, "claude");
    let source = sandbox.tmp().join("host-credential.json");
    let original = r#"{"claudeAiOauth":{"accessToken":"owned-test-secret","expiresAt":1}}"#;
    std::fs::write(&source, original).unwrap();
    let binding = CredentialBinding::to_file(AuthPathResolver::at_home(sandbox.home()), &source);
    let mut entries = sandbox.env().clone();
    entries.set(
        "PATH",
        std::env::join_paths([&local, &sandbox.bin()]).unwrap(),
    );
    let elsewhere = sandbox.tmp().join("elsewhere");
    std::fs::create_dir_all(&elsewhere).unwrap();
    let env = awman::data::config::env::EnvSnapshot::from_instance_env(
        entries
            .iter()
            .map(|(k, v)| (k.to_string_lossy().into(), v.to_string_lossy().into()))
            .collect(),
        elsewhere,
        vec![],
    );
    let monitor = CredentialRefreshMonitor::with_binding_in(
        MonitorConfig {
            tick_interval: Duration::from_secs(60),
            ..Default::default()
        },
        binding,
        &env,
    );
    let agent = AgentName::new("claude").unwrap();
    assert!(matches!(
        monitor.refresh_now(&agent, Duration::from_secs(3)).await,
        RefreshOutcome::Stale { .. }
    ));
    assert!(
        fake.calls().is_empty(),
        "no host ping without a registered checkout"
    );
    drop(monitor);
    let binding = CredentialBinding::to_file(AuthPathResolver::at_home(sandbox.home()), &source);
    let monitor =
        CredentialRefreshMonitor::with_binding_in(MonitorConfig::default(), binding, &env);
    monitor.add_checkout_roots([sandbox.work(), sandbox.tmp().join("retired-checkout")]);
    assert_eq!(monitor.live_lease_count(), 0);
    assert!(fake.calls().is_empty());
    // The two existing synchronous workflow callers use this exact boundary.
    // A successful executable exit without rotation is truthfully stale.
    for _ in 0..2 {
        let outcome = monitor.refresh_now(&agent, Duration::from_secs(3)).await;
        assert!(
            matches!(outcome, RefreshOutcome::Stale { .. }),
            "{outcome:?}"
        );
        assert_eq!(
            fake.calls().len(),
            1,
            "pre-step must respect failure backoff"
        );
    }
    // A new monitor has no previous backoff and starts a real tick when its
    // first lease is registered. It uses the same explicit snapshot.
    drop(monitor);
    let binding = CredentialBinding::to_file(AuthPathResolver::at_home(sandbox.home()), &source);
    let monitor = CredentialRefreshMonitor::with_binding_in(
        MonitorConfig {
            tick_interval: Duration::from_secs(60),
            ..Default::default()
        },
        binding,
        &env,
    );
    monitor.add_checkout_roots([sandbox.work(), sandbox.tmp().join("retired-checkout")]);
    let staged = sandbox.tmp().join("staged.json");
    std::fs::write(&staged, original).unwrap();
    let delivery = RefreshableCredentialDelivery {
        agent,
        spec_agent: "claude",
        credential_env_key: "CLAUDE_CODE_OAUTH_TOKEN",
        staged_path: staged,
        staged_root: sandbox.tmp(),
        initial_fingerprint: CredentialFingerprint::zeroed(),
    };
    let lease = monitor.register(&delivery, "owned-fake-container");
    awman_test_support::wait::wait_for_async(
        "periodic host ping and status",
        Duration::from_secs(3),
        || async {
            (fake.calls().len() == 2
                && monitor
                    .status()
                    .iter()
                    .any(|s| matches!(s.last_outcome, Some(RefreshOutcome::Stale { .. }))))
            .then_some(())
        },
    )
    .await;
    drop(lease);
    assert_eq!(monitor.live_lease_count(), 0);
    drop(monitor);
    assert_eq!(std::fs::read_to_string(source).unwrap(), original);
    for call in fake.calls() {
        assert_eq!(call.argv.len(), 4);
        assert!(awman::engine::ready::GREETINGS.contains(&call.argv[3].as_str()));
        assert_eq!(call.env["HOME"], sandbox.home().to_string_lossy());
        assert!(!call.cwd.starts_with(sandbox.work()));
    }
    sandbox.finish();
}

// ── Rejection check (trigger (d)) ──────────────────────────────────────────
//
// Every scenario drives the production `AuthRejectionRefresh` seam of a real
// monitor with a private sandbox HOME, a private credential source, an owned
// fake `claude` reached only through the snapshot PATH, and event-based waits
// (`hold_until_released` + `wait_until_held`); never the developer's HOME or a
// real host agent.

#[cfg(unix)]
const FAR_EXPIRY_MS: u64 = 4_102_444_800_000;

#[cfg(unix)]
fn oauth_credential(token: &str, expires_at_ms: u64) -> String {
    format!(r#"{{"claudeAiOauth":{{"accessToken":"{token}","expiresAt":{expires_at_ms}}}}}"#)
}

#[cfg(unix)]
fn eligible(
    host_ping: awman::engine::credential_refresh::rejection::HostPingQualification,
) -> awman::engine::credential_refresh::rejection::RejectionEligibility {
    use awman::engine::credential_refresh::rejection::{
        CredentialAuthMode, CredentialRefreshOwner, RejectionEligibility,
    };
    RejectionEligibility {
        refresh_enabled: true,
        refresh_owner: CredentialRefreshOwner::Awman,
        auth_mode: CredentialAuthMode::OAuth,
        host_ping,
    }
}

#[cfg(unix)]
#[tokio::test]
async fn source_lock_wait_revalidates_withdrawal_disable_and_last_lease_drop() {
    use awman::data::auth_recovery::AuthRecoveryReason as R;
    use awman::engine::{
        auth::credential::HostCredentialSource,
        credential_refresh::{
            authority::{lock_root, lock_source_at},
            rejection::{HostPingQualification, RejectionCheckMode, RejectionCheckResult},
        },
    };
    use std::time::Duration;
    let mut fx = RejectionFixture::start(
        "engine::credential_refresh::source_lock_wait_revalidates_withdrawal_disable_and_last_lease_drop",
        RejectionSetup::default(),
    ).await;
    let before = fx.staged_text();
    let root = lock_root(&fx.env, &fx.sandbox.home());
    let source = HostCredentialSource::HostFile {
        path: fx.source.clone(),
    };
    for (case, reason) in [
        (0, R::MethodUnqualified),
        (1, R::RefreshDisabled),
        (2, R::BindingInvalidated),
    ] {
        let qualified = eligible(HostPingQualification::NoToolsQualified);
        fx.monitor
            .enroll_rejection_checks(fx.authority, qualified)
            .unwrap();
        let held = lock_source_at(&root, &source, "claude", Duration::ZERO)
            .await
            .unwrap();
        let checker = fx.checker();
        let cancel = tokio_util::sync::CancellationToken::new();
        let mut check = checker.check_for_rejection(
            rejection_request(fx.authority, RejectionCheckMode::RefreshIfNeeded),
            &cancel,
        );
        assert!(futures_util::poll!(&mut check).is_pending());
        // Let the owned operation reach the held source lock, with no timer.
        tokio::task::yield_now().await;
        match case {
            0 => fx.monitor.withdraw_rejection_checks(fx.authority),
            1 => fx
                .monitor
                .enroll_rejection_checks(
                    fx.authority,
                    awman::engine::credential_refresh::rejection::RejectionEligibility {
                        refresh_enabled: false,
                        ..qualified
                    },
                )
                .unwrap(),
            _ => drop(fx.lease.take()),
        }
        drop(held);
        assert_eq!(check.await, RejectionCheckResult::refused(reason));
        assert_eq!(fx.staged_text(), before);
    }
    fx.assert_fixed_pings(0);
    fx.finish();
}

#[cfg(unix)]
#[tokio::test]
async fn readable_profile_source_does_not_authorize_a_default_account_ping() {
    use awman::data::auth_recovery::AuthRecoveryReason as R;
    use awman::engine::credential_refresh::rejection::{
        HostCheckResult, HostPingQualification, PostReadVerification, RecoveryDeliveryResult,
        RejectionCheckMode,
    };
    let fx = RejectionFixture::start(
        "engine::credential_refresh::readable_profile_source_does_not_authorize_a_default_account_ping",
        RejectionSetup { native_source: false, ..Default::default() },
    ).await;
    fx.monitor
        .enroll_rejection_checks(
            fx.authority,
            eligible(HostPingQualification::NoToolsQualified),
        )
        .unwrap();
    let result = fx.check(RejectionCheckMode::RefreshIfNeeded).await;
    assert_eq!(
        result.host_check,
        HostCheckResult::NotChecked(R::HostCheckUnavailable)
    );
    assert_eq!(result.verification, PostReadVerification::Unchanged);
    std::fs::write(
        &fx.source,
        oauth_credential("test-profile-external-login", FAR_EXPIRY_MS),
    )
    .unwrap();
    let reread = fx.check(RejectionCheckMode::RefreshIfNeeded).await;
    assert!(matches!(
        reread.verification,
        PostReadVerification::Changed(_)
    ));
    assert_eq!(reread.delivery, RecoveryDeliveryResult::Delivered);
    fx.assert_fixed_pings(0);
    fx.finish();
}

#[cfg(all(unix, not(target_os = "macos")))]
#[tokio::test]
async fn rejection_ping_refuses_checkout_program_and_reread_still_works() {
    use awman::data::auth_recovery::AuthRecoveryReason as R;
    use awman::engine::credential_refresh::rejection::{
        HostCheckResult, HostPingQualification, PostReadVerification, RecoveryDeliveryResult,
        RejectionCheckMode,
    };
    let fx = RejectionFixture::start(
        "engine::credential_refresh::rejection_ping_refuses_checkout_program_and_reread_still_works",
        RejectionSetup { ping_in_checkout: true, ..Default::default() },
    ).await;
    fx.monitor
        .enroll_rejection_checks(
            fx.authority,
            eligible(HostPingQualification::NoToolsQualified),
        )
        .unwrap();
    let result = fx.check(RejectionCheckMode::RefreshIfNeeded).await;
    assert_eq!(
        result.host_check,
        HostCheckResult::NotChecked(R::HostCheckUnavailable)
    );
    assert_eq!(result.verification, PostReadVerification::Unchanged);
    std::fs::write(
        &fx.source,
        oauth_credential("test-login-without-host-ping", FAR_EXPIRY_MS),
    )
    .unwrap();
    let result = fx.check(RejectionCheckMode::RereadOnly).await;
    assert!(matches!(
        result.verification,
        PostReadVerification::Changed(_)
    ));
    assert_eq!(result.delivery, RecoveryDeliveryResult::Delivered);
    fx.assert_fixed_pings(0);
    fx.finish();
}

#[cfg(all(unix, not(target_os = "macos")))]
#[tokio::test]
async fn private_ping_cwd_must_also_be_outside_the_checkout() {
    use awman::data::auth_recovery::AuthRecoveryReason as R;
    use awman::engine::credential_refresh::rejection::{
        HostCheckResult, HostPingQualification, RejectionCheckMode,
    };
    let fx = RejectionFixture::start(
        "engine::credential_refresh::private_ping_cwd_must_also_be_outside_the_checkout",
        RejectionSetup {
            scratch_in_checkout: true,
            ..Default::default()
        },
    )
    .await;
    fx.monitor
        .enroll_rejection_checks(
            fx.authority,
            eligible(HostPingQualification::NoToolsQualified),
        )
        .unwrap();
    assert_eq!(
        fx.check(RejectionCheckMode::RefreshIfNeeded)
            .await
            .host_check,
        HostCheckResult::NotChecked(R::HostCheckUnavailable)
    );
    assert!(std::fs::read_dir(fx.sandbox.work())
        .unwrap()
        .all(|entry| !entry
            .unwrap()
            .file_name()
            .to_string_lossy()
            .starts_with("awman-ready-ping-")));
    fx.assert_fixed_pings(0);
    fx.finish();
}

#[cfg(all(unix, not(target_os = "macos")))]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn unknown_expiry_check_requires_changed_token_and_discards_ping_output() {
    use awman::engine::credential_refresh::rejection::{
        HostCheckResult, HostPingQualification, PostReadVerification, RecoveryDeliveryResult,
        RejectionCheckMode,
    };
    let fx = RejectionFixture::start(
        "engine::credential_refresh::unknown_expiry_check_requires_changed_token_and_discards_ping_output",
        RejectionSetup::default(),
    ).await;
    fx.monitor
        .enroll_rejection_checks(
            fx.authority,
            eligible(HostPingQualification::NoToolsQualified),
        )
        .unwrap();
    std::fs::write(
        &fx.source,
        r#"{"claudeAiOauth":{"accessToken":"test-secret-rejected"}}"#,
    )
    .unwrap();
    fx.fake
        .on(&[])
        .hold_until_released()
        .stdout(&"test-secret-provider-output".repeat(8192))
        .stderr("test-secret-stderr");
    let checker = fx.checker();
    let request = rejection_request(fx.authority, RejectionCheckMode::RefreshIfNeeded);
    let task = tokio::spawn(async move {
        checker
            .check_for_rejection(request, &tokio_util::sync::CancellationToken::new())
            .await
    });
    wait_until_held(&fx.fake).await;
    std::fs::write(
        &fx.source,
        r#"{"claudeAiOauth":{"accessToken":"test-secret-unknown-expiry-rotated"}}"#,
    )
    .unwrap();
    fx.fake.release();
    let result = task.await.unwrap();
    assert!(matches!(
        result.verification,
        PostReadVerification::Changed(_)
    ));
    assert_eq!(result.host_check, HostCheckResult::Checked);
    assert_eq!(result.delivery, RecoveryDeliveryResult::Delivered);
    assert_eq!(
        fx.redaction.redact("test-secret-unknown-expiry-rotated"),
        "***"
    );
    assert!(!format!("{result:?}{:?}", fx.monitor.status()).contains("test-secret"));
    fx.assert_fixed_pings(1);
    fx.finish();
}

#[cfg(all(unix, not(target_os = "macos")))]
#[tokio::test]
async fn inherited_host_credentials_provider_and_profile_overrides_refuse_pings() {
    use awman::data::auth_recovery::AuthRecoveryReason as R;
    use awman::engine::credential_refresh::rejection::{
        HostCheckResult, HostPingQualification, RejectionCheckMode,
    };
    for name in [
        "ANTHROPIC_API_KEY",
        "ANTHROPIC_AUTH_TOKEN",
        "CLAUDE_CODE_OAUTH_TOKEN",
        "ANTHROPIC_BASE_URL",
        "CLAUDE_CONFIG_DIR",
        "ANTHROPIC_CUSTOM_HEADERS",
        "CLAUDE_CODE_USE_TEST_PROVIDER",
    ] {
        let fx = RejectionFixture::start(
            "engine::credential_refresh::inherited_host_credentials_provider_and_profile_overrides_refuse_pings",
            RejectionSetup { ping_override: Some(name), ..Default::default() },
        ).await;
        fx.monitor
            .enroll_rejection_checks(
                fx.authority,
                eligible(HostPingQualification::NoToolsQualified),
            )
            .unwrap();
        assert_eq!(
            fx.check(RejectionCheckMode::RefreshIfNeeded)
                .await
                .host_check,
            HostCheckResult::NotChecked(R::HostCheckUnavailable),
            "{name}"
        );
        fx.assert_fixed_pings(0);
        fx.finish();
    }
}

#[cfg(unix)]
#[tokio::test]
async fn missing_live_staged_file_never_counts_as_delivered() {
    use awman::data::auth_recovery::AuthRecoveryReason as R;
    use awman::engine::credential_refresh::rejection::{
        HostPingQualification, PostReadVerification, RecoveryDeliveryResult, RejectionCheckMode,
    };
    let fx = RejectionFixture::start(
        "engine::credential_refresh::missing_live_staged_file_never_counts_as_delivered",
        RejectionSetup::default(),
    )
    .await;
    fx.monitor
        .enroll_rejection_checks(fx.authority, eligible(HostPingQualification::Unproven))
        .unwrap();
    std::fs::remove_file(&fx.staged).unwrap();
    std::fs::write(
        &fx.source,
        oauth_credential("test-new-undeliverable", FAR_EXPIRY_MS),
    )
    .unwrap();
    let result = fx.check(RejectionCheckMode::RereadOnly).await;
    assert!(matches!(
        result.verification,
        PostReadVerification::Changed(_)
    ));
    assert_eq!(
        result.delivery,
        RecoveryDeliveryResult::Unavailable(R::DeliveryFailed)
    );
    assert!(!fx.staged.exists());
    // Failed delivery must not advance the baseline; repairing the route lets
    // the same source change be retried, rather than reported Unchanged.
    std::fs::write(&fx.staged, b"last known good").unwrap();
    let retry = fx.check(RejectionCheckMode::RereadOnly).await;
    assert!(matches!(
        retry.verification,
        PostReadVerification::Changed(_)
    ));
    assert_eq!(retry.delivery, RecoveryDeliveryResult::Delivered);
    fx.assert_fixed_pings(0);
    fx.finish();
}

#[cfg(unix)]
#[tokio::test]
async fn withdrawal_never_reuses_a_checked_handle_revision() {
    use awman::engine::credential_refresh::rejection::{
        HostPingQualification, PostReadVerification, RejectionCheckMode,
    };
    let fx = RejectionFixture::start(
        "engine::credential_refresh::withdrawal_never_reuses_a_checked_handle_revision",
        RejectionSetup::default(),
    )
    .await;
    let eligibility = eligible(HostPingQualification::Unproven);
    fx.monitor
        .enroll_rejection_checks(fx.authority, eligibility)
        .unwrap();
    std::fs::write(
        &fx.source,
        oauth_credential("test-first-handle", FAR_EXPIRY_MS),
    )
    .unwrap();
    let PostReadVerification::Changed(first) =
        fx.check(RejectionCheckMode::RereadOnly).await.verification
    else {
        panic!("missing change")
    };
    fx.monitor.withdraw_rejection_checks(fx.authority);
    assert!(fx.monitor.checked_snapshot(&first).is_none());
    fx.monitor
        .enroll_rejection_checks(fx.authority, eligibility)
        .unwrap();
    assert!(fx.monitor.checked_snapshot(&first).is_none());
    std::fs::write(
        &fx.source,
        oauth_credential("test-second-handle", FAR_EXPIRY_MS),
    )
    .unwrap();
    let PostReadVerification::Changed(second) =
        fx.check(RejectionCheckMode::RereadOnly).await.verification
    else {
        panic!("missing change")
    };
    assert!(second.revision > first.revision);
    assert!(fx.monitor.checked_snapshot(&first).is_none());
    assert_eq!(
        fx.monitor
            .checked_snapshot(&second)
            .unwrap()
            .secret
            .expose(),
        "test-second-handle"
    );
    fx.assert_fixed_pings(0);
    fx.finish();
}

#[cfg(unix)]
#[tokio::test]
async fn withdrawal_during_delivery_stops_remaining_managed_sinks() {
    use awman::engine::{
        auth::{
            credential::{CredentialBinding, CredentialFingerprint},
            RefreshableCredentialDelivery,
        },
        credential_refresh::{
            lease::SourceSink,
            rejection::{HostPingQualification, RecoveryDeliveryResult, RejectionCheckMode},
        },
    };
    use std::sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    };
    let fx = RejectionFixture::start(
        "engine::credential_refresh::withdrawal_during_delivery_stops_remaining_managed_sinks",
        RejectionSetup::default(),
    )
    .await;
    let calls = Arc::new(AtomicUsize::new(0));
    let monitor = Arc::downgrade(&fx.monitor);
    let authority = fx.authority;
    let count = calls.clone();
    let sink = SourceSink(Arc::new(move |_| {
        count.fetch_add(1, Ordering::SeqCst);
        monitor
            .upgrade()
            .unwrap()
            .withdraw_rejection_checks(authority);
        true
    }));
    let binding = CredentialBinding::to_file(
        awman::data::fs::AuthPathResolver::at_home(fx.sandbox.home()),
        &fx.source,
    );
    let delivery = RefreshableCredentialDelivery {
        agent: awman::data::session::AgentName::new("claude").unwrap(),
        spec_agent: "claude",
        credential_env_key: "CLAUDE_CODE_OAUTH_TOKEN",
        staged_path: fx.sandbox.tmp().join("managed-file-never-written"),
        staged_root: fx.sandbox.tmp(),
        initial_fingerprint: CredentialFingerprint::zeroed(),
    };
    let a = fx
        .monitor
        .register_managed(&delivery, "a", binding.clone(), authority.0, sink.clone())
        .unwrap();
    let b = fx
        .monitor
        .register_managed(&delivery, "b", binding, authority.0, sink)
        .unwrap();
    fx.monitor
        .enroll_rejection_checks(authority, eligible(HostPingQualification::Unproven))
        .unwrap();
    // Establish a common delivered baseline after adding the managed leases.
    std::fs::write(
        &fx.source,
        oauth_credential("test-withdraw-during-delivery", FAR_EXPIRY_MS),
    )
    .unwrap();
    let agent = awman::data::session::AgentName::new("claude").unwrap();
    let _ = fx
        .monitor
        .refresh_now(&agent, std::time::Duration::from_secs(3))
        .await;
    // Now exercise withdrawal during the guarded rejection delivery.
    calls.store(0, Ordering::SeqCst);
    fx.monitor
        .enroll_rejection_checks(authority, eligible(HostPingQualification::Unproven))
        .unwrap();
    std::fs::write(
        &fx.source,
        oauth_credential("test-next-withdraw", FAR_EXPIRY_MS),
    )
    .unwrap();
    let result = fx.check(RejectionCheckMode::RereadOnly).await;
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    assert!(matches!(result.delivery, RecoveryDeliveryResult::Uncertain));
    drop((a, b));
    fx.assert_fixed_pings(0);
    fx.finish();
}

#[cfg(all(unix, not(target_os = "macos")))]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn failed_rejection_coalesces_a_queued_near_expiry_pre_step_and_preserves_backoff() {
    use awman::engine::credential_refresh::{
        rejection::{HostPingQualification, PostReadVerification, RejectionCheckMode},
        RefreshOutcome,
    };
    use std::time::Duration;
    let fx = RejectionFixture::start(
        "engine::credential_refresh::failed_rejection_coalesces_a_queued_near_expiry_pre_step_and_preserves_backoff",
        RejectionSetup::default(),
    ).await;
    fx.monitor
        .enroll_rejection_checks(
            fx.authority,
            eligible(HostPingQualification::NoToolsQualified),
        )
        .unwrap();
    std::fs::write(&fx.source, oauth_credential("test-secret-rejected", 1)).unwrap();
    fx.fake.on(&[]).hold_until_released().stdout("hello\n");
    let checker = fx.checker();
    let request = rejection_request(fx.authority, RejectionCheckMode::RefreshIfNeeded);
    let first = tokio::spawn(async move {
        checker
            .check_for_rejection(request, &tokio_util::sync::CancellationToken::new())
            .await
    });
    wait_until_held(&fx.fake).await;
    let agent = awman::data::session::AgentName::new("claude").unwrap();
    let mut queued = Box::pin(fx.monitor.refresh_now(&agent, Duration::from_secs(10)));
    assert!(futures_util::poll!(&mut queued).is_pending());
    fx.fake.release();
    assert_eq!(
        first.await.unwrap().verification,
        PostReadVerification::Unchanged
    );
    assert!(matches!(queued.await, RefreshOutcome::Stale { .. }));
    assert!(matches!(
        fx.monitor.refresh_now(&agent, Duration::from_secs(3)).await,
        RefreshOutcome::Stale { .. }
    ));
    assert_eq!(fx.monitor.status()[0].consecutive_failures, 1);
    fx.assert_fixed_pings(1);
    fx.finish();
}

#[cfg(all(unix, not(target_os = "macos")))]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn timed_out_bound_refresh_records_shared_backoff() {
    use awman::engine::{auth::credential::CredentialBinding, credential_refresh::RefreshOutcome};
    use std::time::Duration;
    let fx = RejectionFixture::start(
        "engine::credential_refresh::timed_out_bound_refresh_records_shared_backoff",
        RejectionSetup::default(),
    )
    .await;
    std::fs::write(&fx.source, oauth_credential("test-secret-rejected", 1)).unwrap();
    fx.fake.on(&[]).hold_until_released();
    let binding = CredentialBinding::to_file(
        awman::data::fs::AuthPathResolver::at_home(fx.sandbox.home()),
        &fx.source,
    );
    let agent = awman::data::session::AgentName::new("claude").unwrap();
    let monitor = fx.monitor.clone();
    let selected = binding.clone();
    let selected_agent = agent.clone();
    let task = tokio::spawn(async move {
        monitor
            .refresh_bound(&selected_agent, selected, Duration::from_secs(1))
            .await
    });
    wait_until_held(&fx.fake).await;
    assert!(matches!(task.await.unwrap(), RefreshOutcome::Stale { .. }));
    assert_eq!(fx.monitor.status()[0].consecutive_failures, 1);
    assert!(matches!(
        fx.monitor
            .refresh_bound(&agent, binding, Duration::from_secs(3))
            .await,
        RefreshOutcome::Stale { .. }
    ));
    assert_eq!(fx.monitor.status()[0].consecutive_failures, 1);
    fx.fake.release();
    fx.assert_fixed_pings(1);
    fx.finish();
}

#[cfg(all(unix, not(target_os = "macos")))]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn dropping_rejection_waiter_cancels_and_reaps_before_unlocking() {
    use awman::engine::{
        auth::credential::HostCredentialSource,
        credential_refresh::{
            authority::{lock_root, lock_source_at},
            rejection::{HostPingQualification, RejectionCheckMode},
        },
    };
    use std::time::Duration;
    let fx = RejectionFixture::start(
        "engine::credential_refresh::dropping_rejection_waiter_cancels_and_reaps_before_unlocking",
        RejectionSetup::default(),
    )
    .await;
    fx.monitor
        .enroll_rejection_checks(
            fx.authority,
            eligible(HostPingQualification::NoToolsQualified),
        )
        .unwrap();
    fx.fake
        .on(&[])
        .spawn_child()
        .hold_until_released()
        .stdout("hello\n");
    let checker = fx.checker();
    let request = rejection_request(fx.authority, RejectionCheckMode::RefreshIfNeeded);
    let task = tokio::spawn(async move {
        checker
            .check_for_rejection(request, &tokio_util::sync::CancellationToken::new())
            .await
    });
    wait_until_held(&fx.fake).await;
    task.abort();
    assert!(task.await.unwrap_err().is_cancelled());
    let root = lock_root(&fx.env, &fx.sandbox.home());
    let source = HostCredentialSource::HostFile {
        path: fx.source.clone(),
    };
    // Acquiring the same lock waits for the owned cleanup operation to finish.
    drop(
        lock_source_at(&root, &source, "claude", Duration::from_secs(5))
            .await
            .unwrap(),
    );
    assert_eq!(fx.monitor.status()[0].consecutive_failures, 1);
    assert!(fx.staged_text().contains("test-secret-rejected"));
    fx.fake.release();
    fx.assert_fixed_pings(1);
    // The support harness also rejects escaped live fake descendants.
    fx.finish();
}

#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cancellation_after_parent_exit_stops_a_descendant_holding_stdout() {
    use awman::data::auth_recovery::AuthRecoveryReason;
    use awman::engine::credential_refresh::rejection::{
        HostPingQualification, RejectionCheckMode, RejectionCheckResult,
    };
    use std::time::Duration;
    let fx = RejectionFixture::start(
        "engine::credential_refresh::cancellation_after_parent_exit_stops_a_descendant_holding_stdout",
        RejectionSetup::default(),
    ).await;
    fx.monitor
        .enroll_rejection_checks(
            fx.authority,
            eligible(HostPingQualification::NoToolsQualified),
        )
        .unwrap();
    fx.fake.on(&[]).spawn_child().stdout("hello\n");
    let cancel = tokio_util::sync::CancellationToken::new();
    let token = cancel.clone();
    let checker = fx.checker();
    let request = rejection_request(fx.authority, RejectionCheckMode::RefreshIfNeeded);
    let task = tokio::spawn(async move { checker.check_for_rejection(request, &token).await });
    let child_pid = awman_test_support::wait::wait_for_async(
        "parent exited and descendant owns stdout",
        Duration::from_secs(3),
        || async {
            fx.fake
                .calls()
                .first()
                .and_then(|call| (call.exit == Some(0)).then_some(call.child_pid).flatten())
        },
    )
    .await;
    cancel.cancel();
    let result = tokio::time::timeout(Duration::from_secs(3), task)
        .await
        .expect("cancellation covers stdout collection")
        .unwrap();
    assert_eq!(
        result,
        RejectionCheckResult::refused(AuthRecoveryReason::BindingInvalidated)
    );
    awman_test_support::wait::wait_for_async(
        "owned descendant terminated",
        Duration::from_secs(3),
        || async {
            match std::fs::read_to_string(format!("/proc/{child_pid}/stat")) {
                Err(_) => Some(()),
                Ok(stat) => stat
                    .rsplit_once(") ")
                    .and_then(|(_, state)| state.starts_with('Z').then_some(())),
            }
        },
    )
    .await;
    fx.assert_fixed_pings(1);
    fx.finish();
}

#[cfg(unix)]
fn rejection_request(
    authority: awman::data::auth_recovery::CredentialAuthorityId,
    mode: awman::engine::credential_refresh::rejection::RejectionCheckMode,
) -> awman::engine::credential_refresh::rejection::RejectionCheckRequest {
    use awman::data::auth_recovery::{AuthFailureReason, RecoveryEpisodeId};
    awman::engine::credential_refresh::rejection::RejectionCheckRequest {
        episode: RecoveryEpisodeId {
            episode_id: uuid::Uuid::new_v4(),
            execution_id: awman::data::ids::ExecutionId::new(),
            stream_generation: 1,
            authority_id: authority,
            workflow_step: None,
        },
        reason: AuthFailureReason::CredentialRejected,
        mode,
    }
}

#[cfg(unix)]
async fn wait_until_held(fake: &awman_test_support::fakes::FakeCli) {
    let fake = fake.clone();
    tokio::task::spawn_blocking(move || {
        fake.wait_until_held(std::time::Duration::from_secs(10));
    })
    .await
    .unwrap();
}

#[cfg(unix)]
#[derive(Clone, Copy)]
struct RejectionSetup {
    /// Bind the host agent's own native store under the sandbox HOME instead
    /// of an explicit profile file.
    native_source: bool,
    /// Leave `claude` off the snapshot PATH.
    ping_missing: bool,
    ping_override: Option<&'static str>,
    ping_in_checkout: bool,
    scratch_in_checkout: bool,
}

#[cfg(unix)]
impl Default for RejectionSetup {
    fn default() -> Self {
        Self {
            // A fake native file store is isolated on non-macOS platforms.
            // macOS uses the real Keychain, which these tests never access.
            native_source: !cfg!(target_os = "macos"),
            ping_missing: false,
            ping_override: None,
            ping_in_checkout: false,
            scratch_in_checkout: false,
        }
    }
}

/// A live legacy-file lease on a private source, reconciled once by the
/// monitor's first tick (which establishes the delivered baseline).
#[cfg(unix)]
struct RejectionFixture {
    sandbox: awman_test_support::TestSandbox,
    fake: awman_test_support::fakes::FakeCli,
    env: awman::data::config::env::EnvSnapshot,
    source: std::path::PathBuf,
    staged: std::path::PathBuf,
    redaction: awman::engine::auth::redaction::RedactionSet,
    monitor: std::sync::Arc<awman::engine::credential_refresh::CredentialRefreshMonitor>,
    lease: Option<awman::engine::credential_refresh::CredentialLease>,
    authority: awman::data::auth_recovery::CredentialAuthorityId,
}

#[cfg(unix)]
impl RejectionFixture {
    async fn start(id: &'static str, setup: RejectionSetup) -> Self {
        use awman::data::{fs::AuthPathResolver, session::AgentName};
        use awman::engine::{
            auth::{
                credential::{CredentialBinding, CredentialFingerprint},
                redaction::RedactionSet,
                RefreshableCredentialDelivery,
            },
            credential_refresh::{CredentialLeaseFactory, CredentialRefreshMonitor, MonitorConfig},
        };
        use std::time::Duration;
        let sandbox = crate::support::sandbox(id);
        let fake = sandbox.install_fake(crate::support::fake_cli_exe(), "claude");
        let path_dir = if setup.ping_in_checkout {
            let local = sandbox.work().join("bin");
            std::fs::create_dir_all(&local).unwrap();
            awman_test_support::exe::install_as(fake.exe(), &local, "claude");
            local
        } else if setup.ping_missing {
            let empty = sandbox.tmp().join("empty-bin");
            std::fs::create_dir_all(&empty).unwrap();
            empty
        } else {
            sandbox.bin().to_path_buf()
        };
        let mut entries = sandbox.env().clone();
        if let Some(name) = setup.ping_override {
            entries.set(name, "test-host-override");
        }
        if setup.scratch_in_checkout {
            entries.set("TMPDIR", sandbox.work());
        }
        entries.set("PATH", std::env::join_paths([&path_dir]).unwrap());
        let elsewhere = sandbox.tmp().join("elsewhere");
        std::fs::create_dir_all(&elsewhere).unwrap();
        let env = awman::data::config::env::EnvSnapshot::from_instance_env(
            entries
                .iter()
                .map(|(k, v)| (k.to_string_lossy().into(), v.to_string_lossy().into()))
                .collect(),
            elsewhere,
            vec![],
        );
        let source = if setup.native_source {
            let dir = sandbox.home().join(".claude");
            std::fs::create_dir_all(&dir).unwrap();
            dir.join(".credentials.json")
        } else {
            sandbox.tmp().join("profile-credential.json")
        };
        std::fs::write(
            &source,
            oauth_credential("test-secret-rejected", FAR_EXPIRY_MS),
        )
        .unwrap();
        let binding =
            CredentialBinding::to_file(AuthPathResolver::at_home(sandbox.home()), &source);
        let monitor = CredentialRefreshMonitor::with_binding_in(
            MonitorConfig {
                tick_interval: Duration::from_secs(60),
                ..Default::default()
            },
            binding,
            &env,
        );
        monitor.add_checkout_roots(vec![sandbox.work()]);
        let root = sandbox.tmp().join("staged");
        awman::data::fs::private_files::create_private_dir(&root).unwrap();
        let staged = root.join(".credentials.json");
        std::fs::write(&staged, b"launch credential").unwrap();
        let delivery = RefreshableCredentialDelivery {
            agent: AgentName::new("claude").unwrap(),
            spec_agent: "claude",
            credential_env_key: "CLAUDE_CODE_OAUTH_TOKEN",
            staged_path: staged.clone(),
            staged_root: root,
            initial_fingerprint: CredentialFingerprint::zeroed(),
        };
        let redaction = RedactionSet::new();
        let lease = monitor.register_redacted_lease(&delivery, "owned-fake", redaction.clone());
        // The first tick reconciles the lease; the far expiry means no ping.
        awman_test_support::wait::wait_for_async(
            "first reconciliation",
            Duration::from_secs(10),
            || async {
                monitor
                    .status()
                    .iter()
                    .any(|s| s.last_outcome.is_some())
                    .then_some(())
            },
        )
        .await;
        assert!(std::fs::read_to_string(&staged)
            .unwrap()
            .contains("test-secret-rejected"));
        assert!(fake.calls().is_empty());
        let authority =
            awman::data::auth_recovery::CredentialAuthorityId(monitor.status()[0].authority_id);
        Self {
            sandbox,
            fake,
            env,
            source,
            staged,
            redaction,
            monitor,
            lease: Some(lease),
            authority,
        }
    }

    fn checker(
        &self,
    ) -> std::sync::Arc<dyn awman::engine::credential_refresh::rejection::AuthRejectionRefresh>
    {
        std::sync::Arc::new(self.monitor.clone())
    }

    async fn check(
        &self,
        mode: awman::engine::credential_refresh::rejection::RejectionCheckMode,
    ) -> awman::engine::credential_refresh::rejection::RejectionCheckResult {
        let cancel = tokio_util::sync::CancellationToken::new();
        self.checker()
            .check_for_rejection(rejection_request(self.authority, mode), &cancel)
            .await
    }

    fn staged_text(&self) -> String {
        std::fs::read_to_string(&self.staged).unwrap()
    }

    /// Every host ping used the fixed greeting, argv and a private cwd, and
    /// carried no credential.
    fn assert_fixed_pings(&self, expected: usize) {
        let calls = self.fake.calls();
        assert_eq!(calls.len(), expected, "{calls:#?}");
        for call in calls {
            assert_eq!(call.argv.len(), 4, "{call:?}");
            assert_eq!(&call.argv[..3], ["--model", "haiku", "--print"]);
            assert!(awman::engine::ready::GREETINGS.contains(&call.argv[3].as_str()));
            assert!(!call.argv.iter().any(|a| a.contains("test-secret")));
            assert!(!call.env.values().any(|v| v.contains("test-secret")));
            assert_eq!(call.env["HOME"], self.sandbox.home().to_string_lossy());
            assert!(!call.cwd.starts_with(self.sandbox.work()));
            assert!(!call.cwd.starts_with(self.sandbox.home()));
            assert!(call
                .cwd
                .file_name()
                .unwrap()
                .to_string_lossy()
                .starts_with("awman-ready-ping-"));
        }
    }

    fn finish(mut self) {
        drop(self.lease.take());
        drop(self.monitor);
        self.sandbox.finish();
    }
}

// Native host-ping fixtures require a file store; macOS uses Keychain.
#[cfg(all(unix, not(target_os = "macos")))]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rejected_unexpired_credential_gets_one_fixed_host_check_and_verified_delivery() {
    use awman::engine::credential_refresh::rejection::{
        HostCheckResult, HostPingQualification, PostReadVerification, RecoveryDeliveryResult,
        RejectionCheckMode,
    };
    use awman::engine::credential_refresh::RefreshOutcome;
    use std::time::Duration;
    let fx = RejectionFixture::start(
        "engine::credential_refresh::rejected_unexpired_credential_gets_one_fixed_host_check_and_verified_delivery",
        RejectionSetup::default(),
    )
    .await;
    // A future expiry means the pre-step guard does nothing on its own.
    let agent = awman::data::session::AgentName::new("claude").unwrap();
    assert!(matches!(
        fx.monitor.refresh_now(&agent, Duration::from_secs(3)).await,
        RefreshOutcome::NotNeeded { .. }
    ));
    assert!(fx.fake.calls().is_empty());
    fx.monitor
        .enroll_rejection_checks(
            fx.authority,
            eligible(HostPingQualification::NoToolsQualified),
        )
        .unwrap();
    fx.fake.on(&[]).hold_until_released().stdout("hello\n");
    let checker = fx.checker();
    let request = rejection_request(fx.authority, RejectionCheckMode::RefreshIfNeeded);
    let task = tokio::spawn(async move {
        let cancel = tokio_util::sync::CancellationToken::new();
        checker.check_for_rejection(request, &cancel).await
    });
    // The host rotates while its ping runs.
    wait_until_held(&fx.fake).await;
    std::fs::write(
        &fx.source,
        oauth_credential("test-secret-rotated", FAR_EXPIRY_MS + 1_000),
    )
    .unwrap();
    fx.fake.release();
    let result = task.await.unwrap();
    let PostReadVerification::Changed(handle) = result.verification else {
        panic!("{result:?}");
    };
    assert_eq!(handle.authority_id, fx.authority);
    assert_eq!(result.delivery, RecoveryDeliveryResult::Delivered);
    assert_eq!(result.host_check, HostCheckResult::Checked);
    assert!(fx.staged_text().contains("test-secret-rotated"));
    assert_eq!(fx.redaction.redact("test-secret-rotated"), "***");
    let verified = fx.monitor.checked_snapshot(&handle).unwrap();
    assert_eq!(verified.secret.expose(), "test-secret-rotated");
    // Handles are owner-local versions: a foreign or stale one resolves nothing.
    let mut stale = handle;
    stale.revision += 1;
    assert!(fx.monitor.checked_snapshot(&stale).is_none());
    let mut foreign = handle;
    foreign.authority_id = awman::data::auth_recovery::CredentialAuthorityId(uuid::Uuid::new_v4());
    assert!(fx.monitor.checked_snapshot(&foreign).is_none());
    let rendered = format!("{result:?}{handle:?}{:?}", fx.monitor.status());
    assert!(!rendered.contains("test-secret"), "{rendered}");
    fx.assert_fixed_pings(1);
    fx.finish();
}

#[cfg(all(unix, not(target_os = "macos")))]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn exit_zero_and_a_new_expiry_without_new_material_prove_nothing() {
    use awman::data::auth_recovery::AuthRecoveryReason;
    use awman::engine::credential_refresh::rejection::{
        HostCheckResult, HostPingQualification, PostReadVerification, RecoveryDeliveryResult,
        RejectionCheckMode,
    };
    let fx = RejectionFixture::start(
        "engine::credential_refresh::exit_zero_and_a_new_expiry_without_new_material_prove_nothing",
        RejectionSetup::default(),
    )
    .await;
    fx.monitor
        .enroll_rejection_checks(
            fx.authority,
            eligible(HostPingQualification::NoToolsQualified),
        )
        .unwrap();
    let before = fx.staged_text();
    fx.fake.on(&[]).hold_until_released().stdout("hello\n");
    let checker = fx.checker();
    let request = rejection_request(fx.authority, RejectionCheckMode::RefreshIfNeeded);
    let task = tokio::spawn(async move {
        let cancel = tokio_util::sync::CancellationToken::new();
        checker.check_for_rejection(request, &cancel).await
    });
    wait_until_held(&fx.fake).await;
    // The file changes and its expiry advances, but the token does not.
    std::fs::write(
        &fx.source,
        oauth_credential("test-secret-rejected", FAR_EXPIRY_MS + 60_000),
    )
    .unwrap();
    fx.fake.release();
    let result = task.await.unwrap();
    assert_eq!(result.verification, PostReadVerification::Unchanged);
    assert_eq!(result.delivery, RecoveryDeliveryResult::NotAttempted);
    assert_eq!(result.host_check, HostCheckResult::Checked);
    assert_eq!(fx.staged_text(), before);
    // A duplicate report neither pings again nor bypasses the shared backoff.
    let duplicate = fx.check(RejectionCheckMode::RefreshIfNeeded).await;
    assert_eq!(duplicate.verification, PostReadVerification::Unchanged);
    assert_eq!(
        duplicate.host_check,
        HostCheckResult::NotChecked(AuthRecoveryReason::RateLimited)
    );
    assert_eq!(fx.monitor.status()[0].consecutive_failures, 1);
    fx.assert_fixed_pings(1);
    fx.finish();
}

#[cfg(unix)]
#[tokio::test]
async fn reread_and_unqualified_checks_never_ping_but_still_deliver_external_changes() {
    use awman::data::auth_recovery::AuthRecoveryReason;
    use awman::engine::credential_refresh::rejection::{
        HostCheckResult, HostPingQualification, PostReadVerification, RecoveryDeliveryResult,
        RejectionCheckMode,
    };
    let fx = RejectionFixture::start(
        "engine::credential_refresh::reread_and_unqualified_checks_never_ping_but_still_deliver_external_changes",
        RejectionSetup::default(),
    )
    .await;
    fx.fake.on(&[]).stdout("hello\n");
    // No-tools qualification is unproven: the host check is unavailable, and
    // the cheap reread still ran.
    fx.monitor
        .enroll_rejection_checks(fx.authority, eligible(HostPingQualification::Unproven))
        .unwrap();
    let unqualified = fx.check(RejectionCheckMode::RefreshIfNeeded).await;
    assert_eq!(unqualified.verification, PostReadVerification::Unchanged);
    assert_eq!(
        unqualified.host_check,
        HostCheckResult::NotChecked(AuthRecoveryReason::MethodUnqualified)
    );
    // The user logs in again on the host; a reread finds and delivers it.
    std::fs::write(
        &fx.source,
        oauth_credential("test-secret-host-login", FAR_EXPIRY_MS),
    )
    .unwrap();
    let reread = fx.check(RejectionCheckMode::RereadOnly).await;
    assert!(matches!(
        reread.verification,
        PostReadVerification::Changed(_)
    ));
    assert_eq!(reread.delivery, RecoveryDeliveryResult::Delivered);
    assert_eq!(reread.host_check, HostCheckResult::SourceChangedExternally);
    assert!(fx.staged_text().contains("test-secret-host-login"));
    assert_eq!(fx.redaction.redact("test-secret-host-login"), "***");
    // Rereads never reschedule the periodic refresh's backoff.
    assert_eq!(fx.monitor.status()[0].consecutive_failures, 0);
    fx.assert_fixed_pings(0);
    fx.finish();
}

#[cfg(unix)]
#[tokio::test]
async fn missing_host_binary_or_descriptor_leaves_other_methods_available() {
    use awman::data::auth_recovery::{AuthRecoveryReason, CredentialAuthorityId};
    use awman::engine::credential_refresh::rejection::{
        HostCheckResult, HostPingQualification, PostReadVerification, RecoveryDeliveryResult,
        RejectionCheckMode, RejectionCheckResult,
    };
    let fx = RejectionFixture::start(
        "engine::credential_refresh::missing_host_binary_or_descriptor_leaves_other_methods_available",
        RejectionSetup {
            ping_missing: true,
            ..Default::default()
        },
    )
    .await;
    // Exercise an actual first-party agent without a refresh descriptor too;
    // an unknown authority alone would not cover this missing-method path.
    let no_descriptor = awman::data::session::AgentName::new("antigravity").unwrap();
    assert!(matches!(
        fx.monitor
            .refresh_now(&no_descriptor, std::time::Duration::from_secs(3))
            .await,
        awman::engine::credential_refresh::RefreshOutcome::Unavailable {
            reason: awman::engine::auth::credential::CredentialReadError::Unsupported,
        }
    ));
    fx.monitor
        .enroll_rejection_checks(
            fx.authority,
            eligible(HostPingQualification::NoToolsQualified),
        )
        .unwrap();
    let missing = fx.check(RejectionCheckMode::RefreshIfNeeded).await;
    assert_eq!(
        missing.host_check,
        HostCheckResult::NotChecked(AuthRecoveryReason::HostCheckUnavailable)
    );
    assert_eq!(missing.verification, PostReadVerification::Unchanged);
    assert_eq!(missing.delivery, RecoveryDeliveryResult::NotAttempted);
    // The reread method continues to work after the host check was unavailable.
    std::fs::write(
        &fx.source,
        oauth_credential("test-secret-after-missing", FAR_EXPIRY_MS),
    )
    .unwrap();
    let reread = fx.check(RejectionCheckMode::RereadOnly).await;
    assert!(matches!(
        reread.verification,
        PostReadVerification::Changed(_)
    ));
    assert_eq!(reread.delivery, RecoveryDeliveryResult::Delivered);
    // An authority with no registration (no descriptor ever bound it) is a
    // typed unavailable method, never an error or a fallback.
    let unknown = CredentialAuthorityId(uuid::Uuid::new_v4());
    assert_eq!(
        fx.monitor
            .enroll_rejection_checks(unknown, eligible(HostPingQualification::NoToolsQualified)),
        Err("unknown_authority")
    );
    let cancel = tokio_util::sync::CancellationToken::new();
    assert_eq!(
        fx.checker()
            .check_for_rejection(
                rejection_request(unknown, RejectionCheckMode::RefreshIfNeeded),
                &cancel
            )
            .await,
        RejectionCheckResult::refused(AuthRecoveryReason::MethodUnqualified)
    );
    assert_eq!(
        fx.checker()
            .check_for_rejection(
                rejection_request(
                    CredentialAuthorityId(uuid::Uuid::nil()),
                    RejectionCheckMode::RereadOnly
                ),
                &cancel
            )
            .await,
        RejectionCheckResult::refused(AuthRecoveryReason::BindingInvalidated)
    );
    assert!(fx.fake.calls().is_empty());
    fx.finish();
}

/// The bound source is the host agent's own native store, so a failed
/// (unparseable) pre-read is something its rewrite can repair.
#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn failed_pre_read_of_the_native_store_permits_one_repairing_check() {
    use awman::engine::credential_refresh::rejection::{
        HostCheckResult, HostPingQualification, PostReadVerification, RecoveryDeliveryResult,
        RejectionCheckMode,
    };
    let fx = RejectionFixture::start(
        "engine::credential_refresh::failed_pre_read_of_the_native_store_permits_one_repairing_check",
        RejectionSetup {
            native_source: true,
            ..Default::default()
        },
    )
    .await;
    fx.monitor
        .enroll_rejection_checks(
            fx.authority,
            eligible(HostPingQualification::NoToolsQualified),
        )
        .unwrap();
    std::fs::write(&fx.source, r#"{"claudeAiOauth":"#).unwrap();
    fx.fake.on(&[]).hold_until_released().stdout("hello\n");
    let checker = fx.checker();
    let request = rejection_request(fx.authority, RejectionCheckMode::RefreshIfNeeded);
    let task = tokio::spawn(async move {
        let cancel = tokio_util::sync::CancellationToken::new();
        checker.check_for_rejection(request, &cancel).await
    });
    wait_until_held(&fx.fake).await;
    std::fs::write(
        &fx.source,
        oauth_credential("test-secret-repaired", FAR_EXPIRY_MS),
    )
    .unwrap();
    fx.fake.release();
    let result = task.await.unwrap();
    assert!(
        matches!(result.verification, PostReadVerification::Changed(_)),
        "{result:?}"
    );
    assert_eq!(result.delivery, RecoveryDeliveryResult::Delivered);
    assert_eq!(result.host_check, HostCheckResult::Checked);
    assert!(fx.staged_text().contains("test-secret-repaired"));
    fx.assert_fixed_pings(1);
    fx.finish();
}

#[cfg(unix)]
#[tokio::test]
async fn failed_pre_read_of_an_explicit_profile_source_never_pings() {
    use awman::data::auth_recovery::AuthRecoveryReason;
    use awman::engine::credential_refresh::rejection::{
        HostCheckResult, HostPingQualification, PostReadVerification, RecoveryDeliveryResult,
        RejectionCheckMode,
    };
    let fx = RejectionFixture::start(
        "engine::credential_refresh::failed_pre_read_of_an_explicit_profile_source_never_pings",
        RejectionSetup {
            native_source: false,
            ..Default::default()
        },
    )
    .await;
    fx.fake.on(&[]).stdout("hello\n");
    fx.monitor
        .enroll_rejection_checks(
            fx.authority,
            eligible(HostPingQualification::NoToolsQualified),
        )
        .unwrap();
    let before = fx.staged_text();
    std::fs::write(&fx.source, r#"{"claudeAiOauth":"#).unwrap();
    let result = fx.check(RejectionCheckMode::RefreshIfNeeded).await;
    assert_eq!(
        result.verification,
        PostReadVerification::Unavailable(AuthRecoveryReason::SourceUnreadable)
    );
    assert_eq!(
        result.host_check,
        HostCheckResult::NotChecked(AuthRecoveryReason::SourceUnreadable)
    );
    assert_eq!(result.delivery, RecoveryDeliveryResult::NotAttempted);
    // A missing credential needs a login, not a ping, even for the profile.
    std::fs::remove_file(&fx.source).unwrap();
    let missing = fx.check(RejectionCheckMode::RefreshIfNeeded).await;
    assert_eq!(
        missing.host_check,
        HostCheckResult::NotChecked(AuthRecoveryReason::SourceUnreadable)
    );
    assert_eq!(fx.staged_text(), before);
    fx.assert_fixed_pings(0);
    fx.finish();
}

#[cfg(all(unix, not(target_os = "macos")))]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn unreadable_post_read_keeps_last_known_good_material() {
    use awman::data::auth_recovery::AuthRecoveryReason;
    use awman::engine::credential_refresh::rejection::{
        HostCheckResult, HostPingQualification, PostReadVerification, RecoveryDeliveryResult,
        RejectionCheckMode,
    };
    let fx = RejectionFixture::start(
        "engine::credential_refresh::unreadable_post_read_keeps_last_known_good_material",
        RejectionSetup::default(),
    )
    .await;
    fx.monitor
        .enroll_rejection_checks(
            fx.authority,
            eligible(HostPingQualification::NoToolsQualified),
        )
        .unwrap();
    let before = fx.staged_text();
    fx.fake.on(&[]).hold_until_released().stdout("hello\n");
    let checker = fx.checker();
    let request = rejection_request(fx.authority, RejectionCheckMode::RefreshIfNeeded);
    let task = tokio::spawn(async move {
        let cancel = tokio_util::sync::CancellationToken::new();
        checker.check_for_rejection(request, &cancel).await
    });
    wait_until_held(&fx.fake).await;
    std::fs::write(&fx.source, b"not a credential").unwrap();
    fx.fake.release();
    let result = task.await.unwrap();
    assert_eq!(
        result.verification,
        PostReadVerification::Unavailable(AuthRecoveryReason::SourceUnreadable)
    );
    assert_eq!(result.host_check, HostCheckResult::Checked);
    assert_eq!(result.delivery, RecoveryDeliveryResult::NotAttempted);
    assert_eq!(fx.staged_text(), before);
    assert!(fx.staged_text().contains("test-secret-rejected"));
    fx.assert_fixed_pings(1);
    fx.finish();
}

#[cfg(unix)]
#[tokio::test]
async fn api_key_provider_owned_disabled_and_unenrolled_authorities_are_refused() {
    use awman::data::auth_recovery::AuthRecoveryReason;
    use awman::engine::credential_refresh::rejection::{
        CredentialAuthMode, CredentialRefreshOwner, HostPingQualification, RejectionCheckMode,
        RejectionCheckResult,
    };
    let mut fx = RejectionFixture::start(
        "engine::credential_refresh::api_key_provider_owned_disabled_and_unenrolled_authorities_are_refused",
        RejectionSetup::default(),
    )
    .await;
    fx.fake.on(&[]).stdout("hello\n");
    let before = fx.staged_text();
    // Even with new material available, a refused authority reads nothing,
    // delivers nothing and never reaches the host.
    std::fs::write(
        &fx.source,
        oauth_credential("test-secret-not-ours", FAR_EXPIRY_MS),
    )
    .unwrap();
    let qualified = eligible(HostPingQualification::NoToolsQualified);
    let cases = [
        (None, AuthRecoveryReason::MethodUnqualified),
        (
            Some(
                awman::engine::credential_refresh::rejection::RejectionEligibility {
                    refresh_enabled: false,
                    ..qualified
                },
            ),
            AuthRecoveryReason::RefreshDisabled,
        ),
        (
            Some(
                awman::engine::credential_refresh::rejection::RejectionEligibility {
                    auth_mode: CredentialAuthMode::ApiKey,
                    ..qualified
                },
            ),
            AuthRecoveryReason::CallerOwned,
        ),
        (
            Some(
                awman::engine::credential_refresh::rejection::RejectionEligibility {
                    refresh_owner: CredentialRefreshOwner::Caller,
                    ..qualified
                },
            ),
            AuthRecoveryReason::CallerOwned,
        ),
        (
            Some(
                awman::engine::credential_refresh::rejection::RejectionEligibility {
                    refresh_owner: CredentialRefreshOwner::Provider,
                    ..qualified
                },
            ),
            AuthRecoveryReason::ProviderOwned,
        ),
    ];
    for (eligibility, reason) in cases {
        match eligibility {
            Some(eligibility) => fx
                .monitor
                .enroll_rejection_checks(fx.authority, eligibility)
                .unwrap(),
            None => fx.monitor.withdraw_rejection_checks(fx.authority),
        }
        for mode in [
            RejectionCheckMode::RefreshIfNeeded,
            RejectionCheckMode::RereadOnly,
        ] {
            assert_eq!(
                fx.check(mode).await,
                RejectionCheckResult::refused(reason),
                "{reason:?}"
            );
        }
    }
    assert_eq!(fx.staged_text(), before);
    // A dropped lease invalidates the binding, even for an eligible owner.
    fx.monitor
        .enroll_rejection_checks(fx.authority, qualified)
        .unwrap();
    drop(fx.lease.take());
    assert_eq!(
        fx.check(RejectionCheckMode::RefreshIfNeeded).await,
        RejectionCheckResult::refused(AuthRecoveryReason::BindingInvalidated)
    );
    fx.assert_fixed_pings(0);
    fx.finish();
}

#[cfg(all(unix, not(target_os = "macos")))]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cancellation_kills_the_host_check_releases_the_lock_and_writes_nothing() {
    use awman::data::auth_recovery::AuthRecoveryReason;
    use awman::engine::{
        auth::credential::HostCredentialSource,
        credential_refresh::{
            authority::{lock_root, lock_source_at},
            rejection::{
                HostCheckResult, HostPingQualification, RejectionCheckMode, RejectionCheckResult,
            },
        },
    };
    use std::time::Duration;
    let fx = RejectionFixture::start(
        "engine::credential_refresh::cancellation_kills_the_host_check_releases_the_lock_and_writes_nothing",
        RejectionSetup::default(),
    )
    .await;
    fx.monitor
        .enroll_rejection_checks(
            fx.authority,
            eligible(HostPingQualification::NoToolsQualified),
        )
        .unwrap();
    let before = fx.staged_text();
    // An already-cancelled request does nothing at all.
    let cancelled = tokio_util::sync::CancellationToken::new();
    cancelled.cancel();
    assert_eq!(
        fx.checker()
            .check_for_rejection(
                rejection_request(fx.authority, RejectionCheckMode::RefreshIfNeeded),
                &cancelled
            )
            .await,
        RejectionCheckResult::refused(AuthRecoveryReason::BindingInvalidated)
    );
    assert!(fx.fake.calls().is_empty());
    fx.fake
        .on(&[])
        .spawn_child()
        .hold_until_released()
        .stdout("hello\n");
    let cancel = tokio_util::sync::CancellationToken::new();
    let checker = fx.checker();
    let request = rejection_request(fx.authority, RejectionCheckMode::RefreshIfNeeded);
    let token = cancel.clone();
    let task = tokio::spawn(async move { checker.check_for_rejection(request, &token).await });
    wait_until_held(&fx.fake).await;
    // New material appears, but the owner invalidates the episode first.
    std::fs::write(
        &fx.source,
        oauth_credential("test-secret-too-late", FAR_EXPIRY_MS),
    )
    .unwrap();
    cancel.cancel();
    assert_eq!(
        task.await.unwrap(),
        RejectionCheckResult::refused(AuthRecoveryReason::BindingInvalidated)
    );
    // The held child was killed (it never recorded an exit) and reaped before
    // the source lock was released.
    let calls = fx.fake.calls();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].exit, None);
    let root = lock_root(&fx.env, &fx.sandbox.home());
    let source = HostCredentialSource::HostFile {
        path: fx.source.clone(),
    };
    drop(
        lock_source_at(&root, &source, "claude", Duration::ZERO)
            .await
            .unwrap(),
    );
    assert_eq!(fx.staged_text(), before);
    // A cancelled host check still counts against the shared backoff: with
    // the source back at the rejected material, the next report cannot ping.
    std::fs::write(
        &fx.source,
        oauth_credential("test-secret-rejected", FAR_EXPIRY_MS),
    )
    .unwrap();
    let next = fx.check(RejectionCheckMode::RefreshIfNeeded).await;
    assert_eq!(
        next.host_check,
        HostCheckResult::NotChecked(AuthRecoveryReason::RateLimited)
    );
    fx.fake.release();
    fx.assert_fixed_pings(1);
    fx.finish();
}

/// A rejection check, a second report and the pre-step guard for the same
/// authority share one gate and one source lock: one host ping in total.
#[cfg(all(unix, not(target_os = "macos")))]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rejection_check_serializes_with_pre_step_refresh_and_coalesces_reports() {
    use awman::engine::credential_refresh::rejection::{
        HostCheckResult, HostPingQualification, PostReadVerification, RecoveryDeliveryResult,
        RejectionCheckMode,
    };
    use awman::engine::credential_refresh::RefreshOutcome;
    use std::time::Duration;
    let fx = RejectionFixture::start(
        "engine::credential_refresh::rejection_check_serializes_with_pre_step_refresh_and_coalesces_reports",
        RejectionSetup::default(),
    )
    .await;
    fx.monitor
        .enroll_rejection_checks(
            fx.authority,
            eligible(HostPingQualification::NoToolsQualified),
        )
        .unwrap();
    fx.fake.on(&[]).hold_until_released().stdout("hello\n");
    let checker = fx.checker();
    let request = rejection_request(fx.authority, RejectionCheckMode::RefreshIfNeeded);
    let first = tokio::spawn(async move {
        let cancel = tokio_util::sync::CancellationToken::new();
        checker.check_for_rejection(request, &cancel).await
    });
    wait_until_held(&fx.fake).await;
    // Both late arrivals start and then wait behind the in-flight check.
    let cancel = tokio_util::sync::CancellationToken::new();
    let second_checker = fx.checker();
    let mut second = second_checker.check_for_rejection(
        rejection_request(fx.authority, RejectionCheckMode::RefreshIfNeeded),
        &cancel,
    );
    assert!(futures_util::poll!(&mut second).is_pending());
    let agent = awman::data::session::AgentName::new("claude").unwrap();
    let mut pre_step = Box::pin(fx.monitor.refresh_now(&agent, Duration::from_secs(30)));
    assert!(futures_util::poll!(&mut pre_step).is_pending());
    std::fs::write(
        &fx.source,
        // Even a rotated credential that remains near expiry must not make
        // the queued pre-step repeat the in-flight host check.
        oauth_credential("test-secret-coalesced", 1),
    )
    .unwrap();
    fx.fake.release();
    let first = first.await.unwrap();
    assert!(matches!(
        first.verification,
        PostReadVerification::Changed(_)
    ));
    assert_eq!(first.host_check, HostCheckResult::Checked);
    // The second report sees the change against what the leases held when it
    // arrived, and does not ping.
    // Both waiters must keep being polled: the fair gate may admit the
    // pre-step before the owned second check, regardless of spawn ordering.
    let (second, pre_step) = tokio::join!(second, pre_step);
    assert!(
        matches!(second.verification, PostReadVerification::Changed(_)),
        "{second:?}"
    );
    assert_eq!(second.delivery, RecoveryDeliveryResult::Delivered);
    assert!(matches!(second.host_check, HostCheckResult::NotChecked(_)));
    assert!(!matches!(
        pre_step,
        RefreshOutcome::Stale { .. } | RefreshOutcome::Unavailable { .. }
    ));
    assert!(fx.staged_text().contains("test-secret-coalesced"));
    fx.assert_fixed_pings(1);
    fx.finish();
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn rejection_check_reports_source_lock_contention_without_reading_or_pinging() {
    use awman::data::auth_recovery::AuthRecoveryReason;
    use awman::engine::{
        auth::credential::HostCredentialSource,
        credential_refresh::{
            authority::{lock_root, source_key},
            rejection::{
                HostPingQualification, PostReadVerification, RejectionCheckMode,
                RejectionCheckResult,
            },
        },
    };
    use std::time::Duration;
    let fx = RejectionFixture::start(
        "engine::credential_refresh::rejection_check_reports_source_lock_contention_without_reading_or_pinging",
        RejectionSetup::default(),
    )
    .await;
    fx.fake.on(&[]).stdout("hello\n");
    fx.monitor
        .enroll_rejection_checks(
            fx.authority,
            eligible(HostPingQualification::NoToolsQualified),
        )
        .unwrap();
    // The first tick created the private lock file; another process holds it.
    let source = HostCredentialSource::HostFile {
        path: fx.source.clone(),
    };
    let path = lock_root(&fx.env, &fx.sandbox.home()).join(source_key(&source, "claude"));
    let mut holder = fx
        .sandbox
        .command("/bin/sh")
        .args([
            "-c",
            "set -eu; exec 9<>\"$1\"; /usr/bin/flock -x 9; printf 'locked\\n'; IFS= read -r release",
            "authority-holder",
        ])
        .arg(&path)
        .stdin(awman_test_support::Stdin::Piped)
        .ready(awman_test_support::Ready::StdoutLine("locked".into()))
        .spawn();
    std::fs::write(
        &fx.source,
        oauth_credential("test-secret-while-locked", FAR_EXPIRY_MS),
    )
    .unwrap();
    assert_eq!(
        fx.check(RejectionCheckMode::RefreshIfNeeded).await,
        RejectionCheckResult::refused(AuthRecoveryReason::LockContended)
    );
    assert!(!fx.staged_text().contains("test-secret-while-locked"));
    holder.stdin().write_all(b"release\n").unwrap();
    assert_eq!(
        holder.wait(Duration::from_secs(5)),
        awman_test_support::Exit::Code(0)
    );
    // Lock contention is transient: the next check proceeds normally.
    let after = fx.check(RejectionCheckMode::RereadOnly).await;
    assert!(matches!(
        after.verification,
        PostReadVerification::Changed(_)
    ));
    fx.assert_fixed_pings(0);
    fx.finish();
}

/// Two accounts of the same agent: a check is scoped to its own authority's
/// source and leases, and delivery outcomes are reported separately from
/// verification.
#[cfg(unix)]
#[tokio::test]
async fn checks_stay_within_one_authority_and_report_failed_or_partial_delivery() {
    use awman::data::auth_recovery::{AuthRecoveryReason, CredentialAuthorityId};
    use awman::data::{fs::AuthPathResolver, session::AgentName};
    use awman::engine::{
        auth::{
            credential::{CredentialBinding, CredentialFingerprint},
            RefreshableCredentialDelivery,
        },
        credential_refresh::{
            lease::SourceSink,
            rejection::{
                AuthRejectionRefresh, HostPingQualification, PostReadVerification,
                RecoveryDeliveryResult, RejectionCheckMode,
            },
            CredentialRefreshMonitor, MonitorConfig,
        },
    };
    use std::sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex,
    };
    use std::time::Duration;
    let sandbox = crate::support::sandbox(
        "engine::credential_refresh::checks_stay_within_one_authority_and_report_failed_or_partial_delivery",
    );
    let fake = sandbox.install_fake(crate::support::fake_cli_exe(), "claude");
    fake.on(&[]).stdout("hello\n");
    let resolver = AuthPathResolver::at_home(sandbox.home());
    let source_a = sandbox.tmp().join("account-a.json");
    let source_b = sandbox.tmp().join("account-b.json");
    std::fs::write(&source_a, oauth_credential("test-secret-a", FAR_EXPIRY_MS)).unwrap();
    std::fs::write(&source_b, oauth_credential("test-secret-b", FAR_EXPIRY_MS)).unwrap();
    let binding_a = CredentialBinding::to_file(resolver.clone(), &source_a);
    let binding_b = CredentialBinding::to_file(resolver, &source_b);
    let monitor = CredentialRefreshMonitor::with_binding_in(
        MonitorConfig {
            tick_interval: Duration::from_secs(60),
            ..Default::default()
        },
        binding_a.clone(),
        &crate::support::env_snapshot(&sandbox),
    );
    let agent = AgentName::new("claude").unwrap();
    let delivery = RefreshableCredentialDelivery {
        agent: agent.clone(),
        spec_agent: "claude",
        credential_env_key: "CLAUDE_CODE_OAUTH_TOKEN",
        staged_path: sandbox.tmp().join("not-written"),
        staged_root: sandbox.tmp(),
        initial_fingerprint: CredentialFingerprint::zeroed(),
    };
    let recording = |seen: Arc<Mutex<Vec<String>>>, accept: Arc<AtomicBool>| {
        SourceSink(Arc::new(move |s| {
            if !accept.load(Ordering::SeqCst) {
                return false;
            }
            seen.lock().unwrap().push(s.secret.expose().to_owned());
            true
        }))
    };
    let (seen_a, seen_a2, seen_b) = (
        Arc::new(Mutex::new(Vec::new())),
        Arc::new(Mutex::new(Vec::new())),
        Arc::new(Mutex::new(Vec::new())),
    );
    let accept_a2 = Arc::new(AtomicBool::new(true));
    let always = Arc::new(AtomicBool::new(true));
    let authority_a = uuid::Uuid::new_v4();
    let authority_b = uuid::Uuid::new_v4();
    let lease_a = monitor
        .register_managed(
            &delivery,
            "a",
            binding_a.clone(),
            authority_a,
            recording(seen_a.clone(), always.clone()),
        )
        .unwrap();
    // The first tick delivers account A; register the rest afterwards and
    // reconcile them explicitly so no background tick races the scenario.
    awman_test_support::wait::wait_for_async("first tick", Duration::from_secs(10), || async {
        (!seen_a.lock().unwrap().is_empty()).then_some(())
    })
    .await;
    let lease_a2 = monitor
        .register_managed(
            &delivery,
            "a2",
            binding_a.clone(),
            authority_a,
            recording(seen_a2.clone(), accept_a2.clone()),
        )
        .unwrap();
    let lease_b = monitor
        .register_managed(
            &delivery,
            "b",
            binding_b.clone(),
            authority_b,
            recording(seen_b.clone(), always.clone()),
        )
        .unwrap();
    monitor
        .refresh_bound(&agent, binding_a, Duration::from_secs(5))
        .await;
    monitor
        .refresh_bound(&agent, binding_b, Duration::from_secs(5))
        .await;
    assert_eq!(seen_a2.lock().unwrap().len(), 1);
    assert_eq!(seen_b.lock().unwrap().len(), 1);
    for authority in [authority_a, authority_b] {
        monitor
            .enroll_rejection_checks(
                CredentialAuthorityId(authority),
                eligible(HostPingQualification::Unproven),
            )
            .unwrap();
    }
    let checker: Arc<dyn AuthRejectionRefresh> = Arc::new(monitor.clone());
    let check = |authority| {
        let checker = checker.clone();
        async move {
            let cancel = tokio_util::sync::CancellationToken::new();
            checker
                .check_for_rejection(
                    rejection_request(
                        CredentialAuthorityId(authority),
                        RejectionCheckMode::RereadOnly,
                    ),
                    &cancel,
                )
                .await
        }
    };
    // Account B rotates. A check for A never reads or delivers B.
    std::fs::write(
        &source_b,
        oauth_credential("test-secret-b-new", FAR_EXPIRY_MS),
    )
    .unwrap();
    let a = check(authority_a).await;
    assert_eq!(a.verification, PostReadVerification::Unchanged);
    assert_eq!(a.delivery, RecoveryDeliveryResult::NotAttempted);
    assert_eq!(seen_b.lock().unwrap().len(), 1);
    let b = check(authority_b).await;
    let PostReadVerification::Changed(handle_b) = b.verification else {
        panic!("{b:?}");
    };
    assert_eq!(handle_b.authority_id, CredentialAuthorityId(authority_b));
    assert_eq!(b.delivery, RecoveryDeliveryResult::Delivered);
    assert_eq!(
        seen_b.lock().unwrap().last().map(String::as_str),
        Some("test-secret-b-new")
    );
    assert!(!seen_a
        .lock()
        .unwrap()
        .iter()
        .any(|s| s.contains("test-secret-b")));
    // Account A rotates while one of its two leases refuses: partial delivery
    // is uncertain, never Delivered, and the baseline is not advanced.
    accept_a2.store(false, Ordering::SeqCst);
    std::fs::write(
        &source_a,
        oauth_credential("test-secret-a-new", FAR_EXPIRY_MS),
    )
    .unwrap();
    let partial = check(authority_a).await;
    let PostReadVerification::Changed(first) = partial.verification else {
        panic!("{partial:?}");
    };
    assert_eq!(partial.delivery, RecoveryDeliveryResult::Uncertain);
    // Once the refusing lease accepts, the same change is delivered.
    accept_a2.store(true, Ordering::SeqCst);
    let retried = check(authority_a).await;
    let PostReadVerification::Changed(second) = retried.verification else {
        panic!("{retried:?}");
    };
    assert!(second.revision > first.revision);
    assert!(monitor.checked_snapshot(&first).is_none());
    assert_eq!(retried.delivery, RecoveryDeliveryResult::Delivered);
    assert_eq!(
        seen_a2.lock().unwrap().last().map(String::as_str),
        Some("test-secret-a-new")
    );
    // Only refusing leases remain: delivery failed, verification still holds.
    drop(lease_a);
    accept_a2.store(false, Ordering::SeqCst);
    std::fs::write(
        &source_a,
        oauth_credential("test-secret-a-third", FAR_EXPIRY_MS),
    )
    .unwrap();
    let failed = check(authority_a).await;
    assert!(matches!(
        failed.verification,
        PostReadVerification::Changed(_)
    ));
    assert_eq!(
        failed.delivery,
        RecoveryDeliveryResult::Unavailable(AuthRecoveryReason::DeliveryFailed)
    );
    assert!(fake.calls().is_empty());
    drop((lease_a2, lease_b, checker, monitor));
    sandbox.finish();
}
