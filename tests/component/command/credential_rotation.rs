//! Real controller + private runtime fake. Staging cannot acknowledge consumption.
use crate::data::credential_updates::{enroll, intent};
use awman::{
    command::automation::controller::*,
    data::{credential_update::*, secret::*, terminal::ViewerIdentity},
    engine::auth::redaction::RedactionSet,
};
use std::{
    future::Future,
    pin::Pin,
    sync::{Arc, Mutex},
};
struct Runtime {
    staged: Mutex<Option<UpdateFence>>,
    refuse: bool,
}
impl CredentialDriver for Runtime {
    fn stage<'a>(
        &'a self,
        fence: &'a UpdateFence,
        material: Arc<CommandSecrets>,
    ) -> Pin<Box<dyn Future<Output = Result<StagedCredential, &'static str>> + Send + 'a>> {
        Box::pin(async move {
            assert_eq!(material.names().collect::<Vec<_>>(), vec!["OPENAI_API_KEY"]);
            if self.refuse {
                return Err("authentication_refused");
            }
            *self.staged.lock().unwrap() = Some(fence.clone());
            Ok(StagedCredential {
                admission_while_pending: true,
            })
        })
    }
}
fn secrets(value: &str) -> Arc<CommandSecrets> {
    Arc::new(
        CommandSecrets::new(vec![("OPENAI_API_KEY".into(), SecretString::new(value))]).unwrap(),
    )
}
#[test]
fn idle_staging_requires_new_generation_consumption_and_isolates_profiles() {
    run(false, crate::support::sandbox("command::credential_rotation::idle_staging_requires_new_generation_consumption_and_isolates_profiles"), |sandbox| async move {
    let (_db, store, e) = crate::data::automation_store::setup(&sandbox.tmp().join("a"));
    let (_db2, store2, e2) = crate::data::automation_store::setup(&sandbox.tmp().join("b"));
    let slot = enroll(&store, &e, CredentialUpdateMethod::Live);
    let other = enroll(&store2, &e2, CredentialUpdateMethod::Live);
    let controller = Arc::new(ExecutionController::default());
    let runtime = Arc::new(Runtime {
        staged: Mutex::new(None),
        refuse: false,
    });
    let redaction = RedactionSet::new();
    redaction.add(SecretString::new("test-secret-old"));
    let host = AutomationHost {
        store: store.clone(),
        command_id: e.command_id.clone(),
        attempt: 1,
        owner_key: e.owner_key.clone(),
        events: None,
        finished: None,
    };
    let enrollment = controller
        .register_credentials(
            host.clone(),
            e.execution_id.clone(),
            runtime.clone(),
            redaction.clone(),
        )
        .unwrap();
    let request = intent(&e, &slot);
    let material = secrets("test-secret-replacement");
    let accepted = controller
        .stage_update(
            &ViewerIdentity::local(),
            &host,
            CredentialUpdateRequest {
                intent: request.clone(),
                secrets: Some(material.clone()),
            },
            None,
        )
        .unwrap();
    // Changed values conflict while protected comparison material is retained.
    assert_eq!(
        controller
            .stage_update(
                &ViewerIdentity::local(),
                &host,
                CredentialUpdateRequest {
                    intent: request.clone(),
                    secrets: Some(secrets("test-secret-conflict"))
                },
                None
            )
            .unwrap_err(),
        "idempotency_conflict"
    );
    let fence = awman_test_support::wait::wait_for_async(
        "generation staged",
        std::time::Duration::from_secs(1),
        || {
            let runtime = runtime.clone();
            async move { runtime.staged.lock().unwrap().clone() }
        },
    )
    .await;
    let pending = store
        .get_credential_update(&e.owner_key, &e.command_id, request.request_id)
        .unwrap()
        .unwrap();
    assert!(!pending.status.is_terminal());
    assert_eq!(pending.credential_generation, 0);
    assert_eq!(
        store2
            .effective_credentials(&e2.owner_key, &e2.execution_id)
            .unwrap()
            .slots[0],
        other
    );
    assert_eq!(
        redaction.redact("test-secret-old test-secret-replacement"),
        "*** ***"
    );
    let mut stale = fence.clone();
    stale.generation -= 1;
    assert!(controller
        .confirm_update(CredentialConsumption::TokenInstalled { fence: stale })
        .is_err());
    let op = controller
        .confirm_update(CredentialConsumption::RequestAuthenticated {
            fence,
            request_sequence: 1,
        })
        .unwrap();
    assert_eq!(op.status, CredentialUpdateStatus::Applied);
    assert_eq!(op.new_execution_id, None);
    assert_eq!(op.new_generation, accepted.new_generation);
    // Once terminal, equal metadata ignores lost comparison bytes and never redelivers.
    let replay = controller
        .stage_update(
            &ViewerIdentity::local(),
            &host,
            CredentialUpdateRequest {
                intent: request,
                secrets: Some(secrets("test-secret-unused-retry")),
            },
            None,
        )
        .unwrap();
    assert_eq!(replay, op);
    drop(enrollment);
    });
}
#[test]
fn cancellation_fences_ack_and_a_file_write_never_passes_live_coverage() {
    run(false, crate::support::sandbox("command::credential_rotation::cancellation_fences_ack_and_a_file_write_never_passes_live_coverage"), |sandbox| async move {
    let (_db, store, e) = crate::data::automation_store::setup(&sandbox.tmp().join("db"));
    let slot = enroll(&store, &e, CredentialUpdateMethod::Live);
    let host = AutomationHost {
        store: store.clone(),
        command_id: e.command_id.clone(),
        attempt: 1,
        owner_key: e.owner_key.clone(),
        events: None,
        finished: None,
    };
    let controller = Arc::new(ExecutionController::default());
    let runtime = Arc::new(Runtime {
        staged: Mutex::new(None),
        refuse: false,
    });
    let enrollment = controller
        .register_credentials(
            host.clone(),
            e.execution_id.clone(),
            runtime.clone(),
            RedactionSet::new(),
        )
        .unwrap();
    let request = intent(&e, &slot);
    let op = controller
        .stage_update(
            &ViewerIdentity::local(),
            &host,
            CredentialUpdateRequest {
                intent: request,
                secrets: Some(secrets("test-secret-staged-only")),
            },
            None,
        )
        .unwrap();
    let fence = awman_test_support::wait::wait_for_async(
        "generation staged",
        std::time::Duration::from_secs(1),
        || {
            let runtime = runtime.clone();
            async move { runtime.staged.lock().unwrap().clone() }
        },
    )
    .await;
    controller.cancel(&e.execution_id);
    assert!(controller
        .confirm_update(CredentialConsumption::TokenInstalled { fence })
        .is_err());
    let result = store
        .get_credential_update(&e.owner_key, &e.command_id, op.request_id)
        .unwrap()
        .unwrap();
    assert_eq!(result.status, CredentialUpdateStatus::Failed);
    assert_eq!(result.generation_state, GenerationState::Unknown);
    drop(enrollment);
    });
}

#[cfg(unix)]
#[test]
fn private_fake_request_consumes_staged_generation_before_live_ack() {
    use awman::engine::credential_refresh::delivery::HelperDirectory;
    run(false, crate::support::sandbox("command::credential_rotation::private_fake_request_consumes_staged_generation_before_live_ack"), |sandbox| async move {
    sandbox.redact("test-secret-fake-request");
    let (_db, store, e) = crate::data::automation_store::setup(&sandbox.tmp().join("db"));
    let slot = enroll(&store, &e, CredentialUpdateMethod::Live);
    let controller = Arc::new(ExecutionController::default());
    let runtime = Arc::new(Runtime {
        staged: Mutex::new(None),
        refuse: false,
    });
    let host = AutomationHost {
        store: store.clone(),
        command_id: e.command_id.clone(),
        attempt: 1,
        owner_key: e.owner_key.clone(),
        events: None,
        finished: None,
    };
    let enrollment = controller
        .register_credentials(
            host.clone(),
            e.execution_id.clone(),
            runtime.clone(),
            RedactionSet::new(),
        )
        .unwrap();
    let request = intent(&e, &slot);
    let material = secrets("test-secret-fake-request");
    controller
        .stage_update(
            &ViewerIdentity::local(),
            &host,
            CredentialUpdateRequest {
                intent: request.clone(),
                secrets: Some(material.clone()),
            },
            None,
        )
        .unwrap();
    let fence = awman_test_support::wait::wait_for_async(
        "generation staged",
        std::time::Duration::from_secs(1),
        || {
            let runtime = runtime.clone();
            async move { runtime.staged.lock().unwrap().clone() }
        },
    )
    .await;
    let root = sandbox.tmp().join("payload-dir");
    awman::data::fs::private_files::create_private_dir(&root).unwrap();
    let directory = HelperDirectory::open(&root).unwrap();
    directory
        .stage(fence.generation, material.get("OPENAI_API_KEY").unwrap())
        .unwrap();
    assert_ne!(
        store
            .get_credential_update(&e.owner_key, &e.command_id, request.request_id)
            .unwrap()
            .unwrap()
            .status,
        CredentialUpdateStatus::Applied
    );
    // A private fake request authenticates with the newly staged value. The
    // script never receives a token in argv, emits one non-secret generation,
    // and reads both marker and token from the same opened descriptor.
    let output=sandbox.command("/bin/sh").args(["-c","set -eu; IFS= read -r expected; exec 3<\"$1\"; IFS= read -r generation <&3; actual=$(cat <&3); test \"$actual\" = \"$expected\"; printf '%s' \"$generation\"","fake-request"]).arg(root.join("payload")).stdin(awman_test_support::Stdin::Bytes(b"test-secret-fake-request\n".to_vec())).run();
    assert_eq!(output.exit, awman_test_support::Exit::Code(0));
    let consumed = String::from_utf8(output.stdout)
        .unwrap()
        .parse::<u64>()
        .unwrap();
    assert_eq!(consumed, fence.generation);
    let op = controller
        .confirm_update(CredentialConsumption::RequestAuthenticated {
            fence,
            request_sequence: 1,
        })
        .unwrap();
    assert_eq!(op.status, CredentialUpdateStatus::Applied);
    assert!(op.new_execution_id.is_none());
    drop(enrollment);
    });
}

struct SourceFailure;
impl CredentialDriver for SourceFailure {
    fn stage<'a>(
        &'a self,
        _: &'a UpdateFence,
        _: Arc<CommandSecrets>,
    ) -> Pin<Box<dyn Future<Output = Result<StagedCredential, &'static str>> + Send + 'a>> {
        Box::pin(async {
            Ok(StagedCredential {
                admission_while_pending: true,
            })
        })
    }
    fn reread(
        &self,
    ) -> Pin<Box<dyn Future<Output = Result<Arc<CommandSecrets>, &'static str>> + Send + '_>> {
        Box::pin(async { Err("source_expired") })
    }
}
#[test]
fn source_expiry_is_pollable_and_preserves_confirmed_generation_and_refresh_owner() {
    run(false, crate::support::sandbox("command::credential_rotation::source_expiry_is_pollable_and_preserves_confirmed_generation_and_refresh_owner"), |sandbox| async move {
    let (_db, store, e) = crate::data::automation_store::setup(&sandbox.tmp().join("db"));
    let slot = crate::data::credential_updates::enroll_source(
        &store,
        &e,
        CredentialUpdateMethod::Live,
        true,
    );
    let controller = Arc::new(ExecutionController::default());
    let host = AutomationHost {
        store: store.clone(),
        command_id: e.command_id.clone(),
        attempt: 1,
        owner_key: e.owner_key.clone(),
        events: None,
        finished: None,
    };
    let enrollment = controller
        .register_credentials(
            host.clone(),
            e.execution_id.clone(),
            Arc::new(SourceFailure),
            RedactionSet::new(),
        )
        .unwrap();
    let request = intent(&e, &slot);
    let op = controller
        .stage_update(
            &ViewerIdentity::local(),
            &host,
            CredentialUpdateRequest {
                intent: request,
                secrets: Some(secrets("test-secret-detached")),
            },
            None,
        )
        .unwrap();
    assert_eq!(op.refresh_owner, RefreshOwner::Caller);
    awman_test_support::wait_for_async(
        "initial staging",
        std::time::Duration::from_secs(1),
        || {
            let store = store.clone();
            let e = e.clone();
            async move {
                store
                    .get_credential_update(&e.owner_key, &e.command_id, op.request_id)
                    .ok()
                    .flatten()
                    .filter(|o| o.reason.as_deref() == Some("awaiting_next_request"))
            }
        },
    )
    .await;
    let fence = UpdateFence {
        command_id: e.command_id.clone(),
        execution_id: e.execution_id.clone(),
        credential_slot: slot.credential_slot.clone(),
        request_id: op.request_id,
        generation: op.new_generation,
    };
    controller
        .confirm_update(CredentialConsumption::TokenInstalled { fence })
        .unwrap();
    let current = store.read_execution(&e.execution_id).unwrap();
    let slot = store
        .effective_credentials(&e.owner_key, &e.execution_id)
        .unwrap()
        .slots
        .remove(0);
    let mut request = intent(&current, &slot);
    request.reread_source = true;
    request.secret_names.clear();
    let op = controller
        .stage_update(
            &ViewerIdentity::local(),
            &host,
            CredentialUpdateRequest {
                intent: request,
                secrets: None,
            },
            None,
        )
        .unwrap();
    assert_eq!(op.refresh_owner, RefreshOwner::Awman);
    let failure = awman_test_support::wait_for_async(
        "source failure result",
        std::time::Duration::from_secs(1),
        || {
            let store = store.clone();
            let e = e.clone();
            async move {
                store
                    .get_credential_update(&e.owner_key, &e.command_id, op.request_id)
                    .ok()
                    .flatten()
                    .filter(|o| o.status.is_terminal())
            }
        },
    )
    .await;
    assert_eq!(failure.reason.as_deref(), Some("source_expired"));
    assert_eq!(failure.credential_generation, slot.credential_generation);
    assert_eq!(failure.generation_state, GenerationState::Confirmed);
    drop(enrollment);
    });
}

fn credential_host(
    store: &awman::data::automation_store::AutomationStore,
    e: &awman::data::automation_records::ExecutionRecord,
) -> AutomationHost {
    AutomationHost {
        store: store.clone(),
        command_id: e.command_id.clone(),
        attempt: 1,
        owner_key: e.owner_key.clone(),
        events: None,
        finished: None,
    }
}

#[test]
fn restart_refusal_has_no_process_turn_terminal_or_command_side_effects() {
    run(false, crate::support::sandbox("command::credential_rotation::restart_refusal_has_no_process_turn_terminal_or_command_side_effects"), |sandbox| async move {
    let (_db, store, e) = crate::data::automation_store::setup(&sandbox.tmp().join("db"));
    let slot = enroll(&store, &e, CredentialUpdateMethod::Restart);
    let host = credential_host(&store, &e);
    let controller = Arc::new(ExecutionController::default());
    let runtime = Arc::new(Runtime {
        staged: Mutex::new(None),
        refuse: false,
    });
    let redaction = RedactionSet::new();
    let _enrollment = controller
        .register_credentials(
            host.clone(),
            e.execution_id.clone(),
            runtime.clone(),
            redaction.clone(),
        )
        .unwrap();
    let request = intent(&e, &slot);
    let before = store.read_execution(&e.execution_id).unwrap();
    assert_eq!(
        controller
            .stage_update(
                &ViewerIdentity::local(),
                &host,
                CredentialUpdateRequest {
                    intent: request.clone(),
                    secrets: Some(secrets("test-secret-refused-restart"))
                },
                None
            )
            .unwrap_err(),
        "native_capability_unavailable"
    );
    assert_eq!(
        serde_json::to_value(store.read_execution(&e.execution_id).unwrap()).unwrap(),
        serde_json::to_value(before).unwrap()
    );
    assert!(store
        .get_credential_update(&e.owner_key, &e.command_id, request.request_id)
        .unwrap()
        .is_none());
    assert_eq!(
        store
            .effective_credentials(&e.owner_key, &e.execution_id)
            .unwrap()
            .slots[0],
        slot
    );
    assert!(runtime.staged.lock().unwrap().is_none());
    assert!(redaction.is_empty());
    drop(_enrollment);
    });
}

#[test]
fn rejected_material_never_changes_redaction_revision_or_admission() {
    run(false, crate::support::sandbox("command::credential_rotation::rejected_material_never_changes_redaction_revision_or_admission"), |sandbox| async move {
    let (_db, store, e) = crate::data::automation_store::setup(&sandbox.tmp().join("db"));
    let slot = enroll(&store, &e, CredentialUpdateMethod::Live);
    let host = credential_host(&store, &e);
    let controller = Arc::new(ExecutionController::default());
    let runtime = Arc::new(Runtime {
        staged: Mutex::new(None),
        refuse: false,
    });
    let redaction = RedactionSet::new();
    redaction.add(SecretString::new("test-secret-confirmed"));
    let _enrollment = controller
        .register_credentials(
            host.clone(),
            e.execution_id.clone(),
            runtime,
            redaction.clone(),
        )
        .unwrap();
    for i in 0..16 {
        let mut request = intent(&e, &slot);
        request.expected_revision += 10;
        let value = format!("test-secret-rejected-{i}");
        assert_eq!(
            controller
                .stage_update(
                    &ViewerIdentity::local(),
                    &host,
                    CredentialUpdateRequest {
                        intent: request,
                        secrets: Some(secrets(&value))
                    },
                    None
                )
                .unwrap_err(),
            "stale_revision"
        );
        assert_eq!(redaction.redact(&value), value);
    }
    assert_eq!(
        controller
            .stage_update(
                &ViewerIdentity::local(),
                &host,
                CredentialUpdateRequest {
                    intent: intent(&e, &slot),
                    secrets: Some(secrets("a"))
                },
                None
            )
            .unwrap_err(),
        "invalid_secrets"
    );
    assert_eq!(
        redaction.redact("ordinary data test-secret-confirmed"),
        "ordinary data ***"
    );
    assert!(!redaction.is_retired());
    assert_eq!(
        store.read_execution(&e.execution_id).unwrap().revision,
        e.revision
    );
    drop(_enrollment);
    });
}

#[test]
fn concurrent_controller_retries_return_one_operation() {
    run(
        true,
        crate::support::sandbox(
            "command::credential_rotation::concurrent_controller_retries_return_one_operation",
        ),
        |sandbox| async move {
            let (_db, store, e) = crate::data::automation_store::setup(&sandbox.tmp().join("db"));
            let slot = enroll(&store, &e, CredentialUpdateMethod::Live);
            let host = credential_host(&store, &e);
            let controller = Arc::new(ExecutionController::default());
            let runtime = Arc::new(Runtime {
                staged: Mutex::new(None),
                refuse: false,
            });
            let _enrollment = controller
                .register_credentials(
                    host.clone(),
                    e.execution_id.clone(),
                    runtime,
                    RedactionSet::new(),
                )
                .unwrap();
            let request = intent(&e, &slot);
            let barrier = Arc::new(std::sync::Barrier::new(2));
            let mut tasks = Vec::new();
            for _ in 0..2 {
                let (controller, host, request, barrier) = (
                    controller.clone(),
                    host.clone(),
                    request.clone(),
                    barrier.clone(),
                );
                tasks.push(tokio::task::spawn_blocking(move || {
                    barrier.wait();
                    controller.stage_update(
                        &ViewerIdentity::local(),
                        &host,
                        CredentialUpdateRequest {
                            intent: request,
                            secrets: Some(secrets("test-secret-identical")),
                        },
                        None,
                    )
                }));
            }
            let first = tasks.remove(0).await.unwrap().unwrap();
            let second = tasks.remove(0).await.unwrap().unwrap();
            assert_eq!(first.request_id, second.request_id);
            assert_eq!(first.new_generation, second.new_generation);
            drop(_enrollment);
        },
    );
}

#[test]
fn ordinary_profile_terminal_requires_a_real_input_grant() {
    run(
        false,
        crate::support::sandbox(
            "command::credential_rotation::ordinary_profile_terminal_requires_a_real_input_grant",
        ),
        |sandbox| async move {
            let (db, store, e) = crate::data::automation_store::setup(&sandbox.tmp().join("db"));
            use awman::{
                data::{
                    daemon_state::FeatureName,
                    terminal::{TerminalOwner, TerminalOwnerInfo},
                },
                engine::terminal_hub::{TerminalHub, TerminalInput, TerminalRegistration},
            };
            let hub = Arc::new(TerminalHub::new(Default::default()));
            let (stdin, _input) = awman::engine::terminal_hub::input_channel();
            let handle = hub.register(
                TerminalRegistration {
                    automation: None,
                    owner: TerminalOwnerInfo {
                        owner: TerminalOwner::Command(e.command_id.clone()),
                        feature: FeatureName::Worker,
                        source: None,
                        attempt: 1,
                        allow_remote_input: false,
                    },
                    agent: "fixture".into(),
                    model: None,
                    cols: 80,
                    rows: 24,
                },
                TerminalInput {
                    stdin,
                    resize: None,
                },
            );
            let id = handle.id().clone();
            let grant = hub.take_control(&id).unwrap();

            db.with_conn(|c| { c.execute("UPDATE agent_executions SET terminal_id=?, automation_mode=NULL, minimum_status_support=NULL, snapshot_json=NULL WHERE execution_id=?", rusqlite::params![id.as_str(), e.execution_id.as_str()])?; Ok(()) }).unwrap();
            let e = store.read_execution(&e.execution_id).unwrap();
            let slot = enroll(&store, &e, CredentialUpdateMethod::Live);
            let host = credential_host(&store, &e);
            let controller = Arc::new(ExecutionController::default());
            let runtime = Arc::new(Runtime {
                staged: Mutex::new(None),
                refuse: false,
            });
            let _enrollment = controller
                .register_credentials(
                    host.clone(),
                    e.execution_id.clone(),
                    runtime,
                    RedactionSet::new(),
                )
                .unwrap();
            assert_eq!(
                controller
                    .stage_update(
                        &ViewerIdentity::local(),
                        &host,
                        CredentialUpdateRequest {
                            intent: intent(&e, &slot),
                            secrets: Some(secrets("test-secret-terminal"))
                        },
                        None
                    )
                    .unwrap_err(),
                "control_held"
            );
            let accepted = controller
                .stage_update(
                    &ViewerIdentity::local(),
                    &host,
                    CredentialUpdateRequest {
                        intent: intent(&e, &slot),
                        secrets: Some(secrets("test-secret-held-terminal")),
                    },
                    Some(&grant),
                )
                .unwrap();
            assert_eq!(accepted.old_execution_id, e.execution_id);
            drop(_enrollment);
        },
    );
}

struct OwnedStage {
    entered: tokio::sync::Notify,
    release: tokio::sync::Notify,
    completed: std::sync::atomic::AtomicBool,
    retirements: std::sync::atomic::AtomicUsize,
}
impl CredentialDriver for OwnedStage {
    fn stage<'a>(
        &'a self,
        _: &'a UpdateFence,
        _: Arc<CommandSecrets>,
    ) -> Pin<Box<dyn Future<Output = Result<StagedCredential, &'static str>> + Send + 'a>> {
        Box::pin(async move {
            self.entered.notify_one();
            self.release.notified().await;
            self.completed
                .store(true, std::sync::atomic::Ordering::SeqCst);
            Ok(StagedCredential {
                admission_while_pending: false,
            })
        })
    }
    fn retire(&self) {
        self.retirements
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    }
}
#[test]
fn cancelled_delivery_keeps_its_owned_task_until_late_writer_cleanup() {
    run(false, crate::support::sandbox("command::credential_rotation::cancelled_delivery_keeps_its_owned_task_until_late_writer_cleanup"), |sandbox| async move {
    let (_db, store, e) = crate::data::automation_store::setup(&sandbox.tmp().join("db"));
    let slot = enroll(&store, &e, CredentialUpdateMethod::Live);
    let host = credential_host(&store, &e);
    let controller = Arc::new(ExecutionController::default());
    let driver = Arc::new(OwnedStage {
        entered: Default::default(),
        release: Default::default(),
        completed: Default::default(),
        retirements: Default::default(),
    });
    let _enrollment = controller
        .register_credentials(
            host.clone(),
            e.execution_id.clone(),
            driver.clone(),
            RedactionSet::new(),
        )
        .unwrap();
    let accepted = controller
        .stage_update(
            &ViewerIdentity::local(),
            &host,
            CredentialUpdateRequest {
                intent: intent(&e, &slot),
                secrets: Some(secrets("test-secret-owned-stage")),
            },
            None,
        )
        .unwrap();
    tokio::time::timeout(std::time::Duration::from_secs(1), driver.entered.notified())
        .await
        .unwrap();
    controller.cancel(&e.execution_id);
    let failed = store
        .get_credential_update(&e.owner_key, &e.command_id, accepted.request_id)
        .unwrap()
        .unwrap();
    assert_eq!(failed.status, CredentialUpdateStatus::Failed);
    assert_eq!(failed.generation_state, GenerationState::Unknown);
    assert!(!driver.completed.load(std::sync::atomic::Ordering::SeqCst));
    driver.release.notify_one();
    awman_test_support::wait_for_async(
        "late delivery retired",
        std::time::Duration::from_secs(1),
        || {
            let driver = driver.clone();
            async move {
                (driver.completed.load(std::sync::atomic::Ordering::SeqCst)
                    && driver.retirements.load(std::sync::atomic::Ordering::SeqCst) >= 2)
                    .then_some(())
            }
        },
    )
    .await;
    drop(_enrollment);
    });
}

#[test]
fn redaction_capacity_failure_is_pollable_without_retiring_existing_output() {
    run(false, crate::support::sandbox("command::credential_rotation::redaction_capacity_failure_is_pollable_without_retiring_existing_output"), |sandbox| async move {
    let (_db, store, e) = crate::data::automation_store::setup(&sandbox.tmp().join("db"));
    let slot = enroll(&store, &e, CredentialUpdateMethod::Live);
    let host = credential_host(&store, &e);
    let controller = Arc::new(ExecutionController::default());
    let runtime = Arc::new(Runtime {
        staged: Mutex::new(None),
        refuse: false,
    });
    let redaction = RedactionSet::new();
    // Original plus base64 leave 547 bytes, less than one maximum-sized token.
    redaction
        .try_add_many([SecretString::new("x".repeat(7_190_001))])
        .unwrap();
    assert!(!redaction.is_retired());
    let _enrollment = controller
        .register_credentials(
            host.clone(),
            e.execution_id.clone(),
            runtime.clone(),
            redaction.clone(),
        )
        .unwrap();
    let accepted = controller
        .stage_update(
            &ViewerIdentity::local(),
            &host,
            CredentialUpdateRequest {
                intent: intent(&e, &slot),
                secrets: Some(secrets(&"y".repeat(8192))),
            },
            None,
        )
        .unwrap();
    assert_eq!(accepted.status, CredentialUpdateStatus::Failed);
    assert_eq!(accepted.reason.as_deref(), Some("output_incomplete"));
    assert_eq!(
        store
            .get_credential_update(&e.owner_key, &e.command_id, accepted.request_id)
            .unwrap(),
        Some(accepted)
    );
    assert!(!redaction.is_retired());
    assert_eq!(redaction.redact("ordinary output"), "ordinary output");
    assert!(runtime.staged.lock().unwrap().is_none());
    drop(_enrollment);
    });
}

#[test]
fn timed_out_delivery_is_pollable_before_owned_writer_finishes() {
    run(false, crate::support::sandbox(
        "command::credential_rotation::timed_out_delivery_is_pollable_before_owned_writer_finishes",
    ), |sandbox| async move {
    let (_db, store, e) = crate::data::automation_store::setup(&sandbox.tmp().join("db"));
    let slot = enroll(&store, &e, CredentialUpdateMethod::Live);
    let host = credential_host(&store, &e);
    let controller = Arc::new(ExecutionController::default());
    let driver = Arc::new(OwnedStage {
        entered: Default::default(),
        release: Default::default(),
        completed: Default::default(),
        retirements: Default::default(),
    });
    let enrollment = controller
        .register_credentials(
            host.clone(),
            e.execution_id.clone(),
            driver.clone(),
            RedactionSet::new(),
        )
        .unwrap();
    let accepted = controller
        .stage_update(
            &ViewerIdentity::local(),
            &host,
            CredentialUpdateRequest {
                intent: intent(&e, &slot),
                secrets: Some(secrets("test-secret-timeout-stage")),
            },
            None,
        )
        .unwrap();
    tokio::time::timeout(std::time::Duration::from_secs(1), driver.entered.notified())
        .await
        .unwrap();
    let failure = awman_test_support::wait_for_async(
        "pollable delivery timeout",
        std::time::Duration::from_secs(3),
        || {
            let (store, e) = (store.clone(), e.clone());
            async move {
                store
                    .get_credential_update(&e.owner_key, &e.command_id, accepted.request_id)
                    .unwrap()
                    .filter(|o| o.status == CredentialUpdateStatus::Failed)
            }
        },
    )
    .await;
    assert_eq!(failure.reason.as_deref(), Some("application_unconfirmed"));
    assert_eq!(failure.generation_state, GenerationState::Unknown);
    assert!(!driver.completed.load(std::sync::atomic::Ordering::SeqCst));
    driver.release.notify_one();
    awman_test_support::wait_for_async(
        "timed out writer retired",
        std::time::Duration::from_secs(1),
        || {
            let driver = driver.clone();
            async move {
                (driver.completed.load(std::sync::atomic::Ordering::SeqCst)
                    && driver.retirements.load(std::sync::atomic::Ordering::SeqCst) >= 2)
                    .then_some(())
            }
        },
    )
    .await;
    assert_eq!(
        store
            .get_credential_update(&e.owner_key, &e.command_id, accepted.request_id)
            .unwrap(),
        Some(failure)
    );
    drop(enrollment);
    });
}

/// Run `body` on its own runtime and close the sandbox only once that
/// runtime, and every task it spawned, is gone. A delivery task parked on its
/// stop token still holds the store, and Windows cannot remove an open
/// database.
fn run<F, Fut>(multi_thread: bool, sandbox: awman_test_support::TestSandbox, body: F)
where
    F: FnOnce(Arc<awman_test_support::TestSandbox>) -> Fut,
    Fut: Future<Output = ()>,
{
    let sandbox = Arc::new(sandbox);
    let mut builder = if multi_thread {
        let mut builder = tokio::runtime::Builder::new_multi_thread();
        builder.worker_threads(2);
        builder
    } else {
        tokio::runtime::Builder::new_current_thread()
    };
    let runtime = builder.enable_all().build().unwrap();
    runtime.block_on(body(sandbox.clone()));
    drop(runtime);
    Arc::try_unwrap(sandbox)
        .unwrap_or_else(|_| panic!("the test body kept the sandbox"))
        .finish();
}

// ── WI 0077: live auth-recovery routes and delivery ──────────────────────

mod auth_recovery_routes {
    use awman::command::automation::controller::*;
    use awman::data::auth_recovery::{
        AuthFailureReason, AuthRecoveryNextAction, AuthRecoveryReason, CredentialAuthorityId,
        RecoveryEpisodeId,
    };
    use awman::data::config::agents::AgentAuthMode;
    use awman::data::ids::ExecutionId;
    use awman::engine::agent_runtime::auth_recovery::RecoveryDeliveryRequest;
    use awman::engine::credential_refresh::rejection::{
        AuthRejectionRefresh, CheckedCredential, CredentialAuthMode, CredentialRefreshOwner,
        HostCheckResult, HostPingQualification, PostReadVerification, RecoveryDeliveryResult,
        RejectionCheckMode, RejectionCheckRequest,
    };
    use std::path::Path;
    use std::sync::Arc;
    use tokio_util::sync::CancellationToken;

    fn episode(execution: &ExecutionId, authority: CredentialAuthorityId) -> RecoveryEpisodeId {
        RecoveryEpisodeId {
            episode_id: uuid::Uuid::new_v4(),
            execution_id: execution.clone(),
            stream_generation: 1,
            authority_id: authority,
            workflow_step: None,
        }
    }

    fn request(episode: &RecoveryEpisodeId, mode: RejectionCheckMode) -> RejectionCheckRequest {
        RejectionCheckRequest {
            episode: episode.clone(),
            reason: AuthFailureReason::RootAuthBlocked,
            mode,
        }
    }

    fn write(path: &Path, content: &str) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, content).unwrap();
    }

    const PROVIDER_OWNED: HostCheckResult =
        HostCheckResult::NotChecked(AuthRecoveryReason::ProviderOwned);

    #[test]
    fn route_classification_follows_the_capability_matrix() {
        use AuthRecoveryReason as R;
        use RecoveryAgent as G;
        use SelectedCredential as S;
        let classify = |agent, credential| {
            classify_recovery_route(&RecoveryRouteFacts {
                agent,
                credential,
                auth_mode: AgentAuthMode::Keychain,
                refresh_enabled: true,
                program_status_enabled: true,
            })
        };
        // Claude C1 is the only awman-owned monitor route.
        let c1 = classify(G::Claude, S::StagedHostOauthFile);
        assert_eq!(c1.method, RecoveryMethod::MonitorLeases);
        assert_eq!(
            c1.login_action,
            AuthRecoveryNextAction::AuthenticateOnOwnerHost
        );
        let eligibility = c1.rejection_eligibility(true).unwrap();
        assert_eq!(eligibility.refresh_owner, CredentialRefreshOwner::Awman);
        assert_eq!(eligibility.auth_mode, CredentialAuthMode::OAuth);
        assert_eq!(eligibility.host_ping, HostPingQualification::Unproven);
        // Live-mounted provider stores are observed only.
        for agent in [G::Codex, G::OpenCode, G::Cline] {
            let d = classify(agent, S::LiveProviderStore);
            assert_eq!(d.method, RecoveryMethod::ProviderStoreWatch, "{agent:?}");
            assert_eq!(d.refresh_owner, CredentialRefreshOwner::Provider);
            assert!(
                d.rejection_eligibility(true).is_none(),
                "never a host check"
            );
        }
        let unsupported = [
            (G::Claude, S::HostOauthEnv, R::FrozenEnvironment),
            (G::Claude, S::CallerEnv, R::CallerOwned),
            (G::Claude, S::CallerHelper, R::CallerOwned),
            (G::Claude, S::PrivateProviderStore, R::ProviderOwned),
            (G::Codex, S::CallerEnv, R::CallerOwned),
            (G::Codex, S::CallerHelper, R::CallerOwned),
            (G::Codex, S::PrivateProviderStore, R::ProviderOwned),
            (G::OpenCodeV2, S::CallerEnv, R::CallerOwned),
            (G::OpenCodeV2, S::PrivateProviderStore, R::ProviderOwned),
            (G::Cursor, S::CallerEnv, R::CallerOwned),
            (G::Cursor, S::PrivateProviderStore, R::ProviderOwned),
            (G::Copilot, S::CallerEnv, R::CallerOwned),
            (G::Copilot, S::LiveProviderStore, R::MethodUnqualified),
            (G::Antigravity, S::OneShotHostFile, R::MethodUnqualified),
            (G::Antigravity, S::StagedHostOauthFile, R::MethodUnqualified),
            (G::Custom, S::CallerEnv, R::CallerOwned),
            (G::Custom, S::StagedHostOauthFile, R::MethodUnqualified),
            (G::Custom, S::LiveProviderStore, R::MethodUnqualified),
            (G::Custom, S::NoneSelected, R::MethodUnqualified),
        ];
        for (agent, credential, reason) in unsupported {
            let d = classify(agent, credential);
            assert_eq!(d.method, RecoveryMethod::None, "{agent:?} {credential:?}");
            assert_eq!(d.unsupported, Some(reason), "{agent:?} {credential:?}");
            assert!(d.rejection_eligibility(true).is_none());
        }
        // A caller key never becomes a subscription refresh.
        let key = classify(G::Claude, S::CallerEnv);
        assert_eq!(key.auth_mode, CredentialAuthMode::ApiKey);
        assert_eq!(
            key.login_action,
            AuthRecoveryNextAction::UpdateCallerCredential
        );
        // Opt-outs win, and passthrough/none never stage host material.
        for (refresh, status, reason) in [
            (false, true, R::RefreshDisabled),
            (true, false, R::ProgramStatusDisabled),
        ] {
            let d = classify_recovery_route(&RecoveryRouteFacts {
                agent: G::Claude,
                credential: S::StagedHostOauthFile,
                auth_mode: AgentAuthMode::Keychain,
                refresh_enabled: refresh,
                program_status_enabled: status,
            });
            assert_eq!(d.unsupported, Some(reason));
        }
        for mode in [AgentAuthMode::Passthrough, AgentAuthMode::None] {
            let d = classify_recovery_route(&RecoveryRouteFacts {
                agent: G::Claude,
                credential: S::StagedHostOauthFile,
                auth_mode: mode,
                refresh_enabled: true,
                program_status_enabled: true,
            });
            assert_eq!(d.method, RecoveryMethod::None);
        }
        assert_eq!(RecoveryAgent::from_definition("claude", false), G::Custom);
        assert_eq!(
            RecoveryAgent::from_definition("opencode-v2", true),
            G::OpenCodeV2
        );
    }

    #[tokio::test]
    async fn provider_store_watch_isolates_accounts_and_keeps_last_known_good() {
        let sandbox = crate::support::sandbox(
            "command::credential_rotation::auth_recovery_routes::provider_store_watch_isolates_accounts_and_keeps_last_known_good",
        );
        let home_a = sandbox.root().join("account-a");
        let home_b = sandbox.root().join("account-b");
        let files_a = ProviderStoreWatch::store_files(RecoveryAgent::Codex, &home_a).unwrap();
        let files_b = ProviderStoreWatch::store_files(RecoveryAgent::Codex, &home_b).unwrap();
        assert!(ProviderStoreWatch::store_files(RecoveryAgent::Claude, &home_a).is_none());
        write(&files_a[0], "{\"tokens\":\"a-1\"}");
        write(&files_b[0], "{\"tokens\":\"b-1\"}");
        let (a, b) = (
            CredentialAuthorityId(uuid::Uuid::new_v4()),
            CredentialAuthorityId(uuid::Uuid::new_v4()),
        );
        let watch_a = ProviderStoreWatch::open(a, files_a.clone()).unwrap();
        let watch_b = ProviderStoreWatch::open(b, files_b.clone()).unwrap();
        let execution = ExecutionId::new();
        let (ep_a, ep_b) = (episode(&execution, a), episode(&execution, b));
        let cancel = CancellationToken::new();
        // Unchanged: never a host check for a provider-owned source.
        for mode in [
            RejectionCheckMode::RereadOnly,
            RejectionCheckMode::RefreshIfNeeded,
        ] {
            let r = watch_a
                .check_for_rejection(request(&ep_a, mode), &cancel)
                .await;
            assert_eq!(r.verification, PostReadVerification::Unchanged);
            assert_eq!(r.host_check, PROVIDER_OWNED);
        }
        // The host provider logs in again on account A only.
        write(&files_a[0], "{\"tokens\":\"a-2\"}");
        let r = watch_b
            .check_for_rejection(request(&ep_b, RejectionCheckMode::RereadOnly), &cancel)
            .await;
        assert_eq!(
            r.verification,
            PostReadVerification::Unchanged,
            "B never sees A"
        );
        let r = watch_a
            .check_for_rejection(request(&ep_a, RejectionCheckMode::RereadOnly), &cancel)
            .await;
        let PostReadVerification::Changed(handle) = r.verification else {
            panic!("A's change is observed: {r:?}");
        };
        assert_eq!(
            r.delivery,
            RecoveryDeliveryResult::Delivered,
            "the live mount carries it"
        );
        assert_eq!(r.host_check, HostCheckResult::SourceChangedExternally);
        assert!(watch_a.resolve(&handle));
        assert!(!watch_a.usable(&handle), "a change is never usability");
        assert!(!watch_b.resolve(&handle), "a foreign handle never resolves");
        // A foreign episode is refused before any read.
        let r = watch_a
            .check_for_rejection(request(&ep_b, RejectionCheckMode::RereadOnly), &cancel)
            .await;
        assert_eq!(
            r.verification,
            PostReadVerification::Unavailable(AuthRecoveryReason::BindingInvalidated)
        );
        // The store disappears (logout): a login is needed; the baseline is
        // kept, so restoring the same login is not a change.
        std::fs::remove_file(&files_a[0]).unwrap();
        let r = watch_a
            .check_for_rejection(request(&ep_a, RejectionCheckMode::RereadOnly), &cancel)
            .await;
        assert_eq!(
            r.verification,
            PostReadVerification::Unavailable(AuthRecoveryReason::LoginNeeded)
        );
        assert_eq!(r.delivery, RecoveryDeliveryResult::NotAttempted);
        // Unreadable (a directory in its place) is not a login signal.
        std::fs::create_dir_all(&files_a[0]).unwrap();
        let r = watch_a
            .check_for_rejection(request(&ep_a, RejectionCheckMode::RereadOnly), &cancel)
            .await;
        assert_eq!(
            r.verification,
            PostReadVerification::Unavailable(AuthRecoveryReason::SourceUnreadable)
        );
        std::fs::remove_dir(&files_a[0]).unwrap();
        write(&files_a[0], "{\"tokens\":\"a-2\"}");
        let r = watch_a
            .check_for_rejection(request(&ep_a, RejectionCheckMode::RereadOnly), &cancel)
            .await;
        assert_eq!(r.verification, PostReadVerification::Unchanged);
        assert!(
            watch_a.resolve(&handle),
            "last verified version still current"
        );
        // A newer change supersedes the old handle.
        write(&files_a[0], "{\"tokens\":\"a-3\"}");
        let r = watch_a
            .check_for_rejection(request(&ep_a, RejectionCheckMode::RereadOnly), &cancel)
            .await;
        assert!(
            matches!(r.verification, PostReadVerification::Changed(h) if h.revision > handle.revision)
        );
        assert!(!watch_a.resolve(&handle));
        // Cancellation and withdrawal refuse everything.
        let cancelled = CancellationToken::new();
        cancelled.cancel();
        let r = watch_a
            .check_for_rejection(request(&ep_a, RejectionCheckMode::RereadOnly), &cancelled)
            .await;
        assert_eq!(r.delivery, RecoveryDeliveryResult::NotAttempted);
        watch_a.withdraw();
        write(&files_a[0], "{\"tokens\":\"a-4\"}");
        let r = watch_a
            .check_for_rejection(request(&ep_a, RejectionCheckMode::RereadOnly), &cancel)
            .await;
        assert_eq!(
            r.verification,
            PostReadVerification::Unavailable(AuthRecoveryReason::BindingInvalidated)
        );
        // A known missing launch store becoming present is an outside change.
        let fresh = sandbox.root().join("account-c");
        let files_c = ProviderStoreWatch::store_files(RecoveryAgent::Cline, &fresh).unwrap();
        let c = CredentialAuthorityId(uuid::Uuid::new_v4());
        let watch_c = ProviderStoreWatch::open(c, files_c.clone()).unwrap();
        write(&files_c[0], "{}");
        let r = watch_c
            .check_for_rejection(
                request(&episode(&execution, c), RejectionCheckMode::RereadOnly),
                &cancel,
            )
            .await;
        assert!(matches!(r.verification, PostReadVerification::Changed(_)));
        assert_eq!(r.host_check, HostCheckResult::SourceChangedExternally);
        assert!(
            ProviderStoreWatch::open(CredentialAuthorityId(uuid::Uuid::nil()), files_c).is_err()
        );
        assert!(ProviderStoreWatch::open(c, vec!["relative/auth.json".into()]).is_err());
    }

    #[tokio::test]
    async fn acquisition_delivery_and_consumption_are_separate_facts() {
        let sandbox = crate::support::sandbox(
            "command::credential_rotation::auth_recovery_routes::acquisition_delivery_and_consumption_are_separate_facts",
        );
        let files =
            ProviderStoreWatch::store_files(RecoveryAgent::OpenCode, sandbox.root()).unwrap();
        write(&files[0], "{\"anthropic\":\"one\"}");
        let authority = CredentialAuthorityId(uuid::Uuid::new_v4());
        let watch = ProviderStoreWatch::open(authority, files.clone()).unwrap();
        let controller = Arc::new(ExecutionController::default());
        let execution = ExecutionId::new();
        let enrollment = controller
            .enroll_auth_recovery(AuthRecoveryEnrollmentRequest {
                execution_id: execution.clone(),
                authority_id: authority,
                route: watch.clone(),
                continuation: ContinuationQualification::Unproven,
                writers: WriterBoundary::AllWritersGated,
            })
            .unwrap();
        let checker = enrollment.recording_checker(watch.clone());
        let ep = episode(&execution, authority);
        let cancel = CancellationToken::new();
        let r = checker
            .check_for_rejection(request(&ep, RejectionCheckMode::RereadOnly), &cancel)
            .await;
        assert_eq!(r.verification, PostReadVerification::Unchanged);
        assert_eq!(enrollment.facts(&ep), None, "nothing acquired yet");
        write(&files[0], "{\"anthropic\":\"two\"}");
        let r = checker
            .check_for_rejection(request(&ep, RejectionCheckMode::RereadOnly), &cancel)
            .await;
        let PostReadVerification::Changed(handle) = r.verification else {
            panic!("changed: {r:?}");
        };
        let facts = enrollment.facts(&ep).unwrap();
        assert_eq!(facts.acquired, Some(handle.revision));
        assert_eq!(facts.delivered, Some(handle.revision));
        assert_eq!(
            facts.consumed, None,
            "a file replacement is not consumption"
        );
        assert_eq!(facts.continuation, ContinuationFact::NotWritten);
        // Consumption needs generation-bound native evidence after delivery.
        let stale = RecoveryConsumption::TokenInstalled {
            stream_generation: 2,
        };
        assert!(enrollment.record_consumption(&ep, handle, stale).is_err());
        let early = RecoveryConsumption::RequestAuthenticated {
            stream_generation: 1,
            request_sequence: 1,
        };
        assert!(enrollment.record_consumption(&ep, handle, early).is_err());
        let foreign = CheckedCredential {
            authority_id: CredentialAuthorityId(uuid::Uuid::new_v4()),
            revision: handle.revision,
        };
        let installed = RecoveryConsumption::TokenInstalled {
            stream_generation: 1,
        };
        assert!(enrollment
            .record_consumption(&ep, foreign, installed)
            .is_err());
        assert!(enrollment
            .record_consumption(&ep, handle, installed)
            .is_ok());
        assert_eq!(
            enrollment.facts(&ep).unwrap().consumed,
            Some(handle.revision)
        );
        // The adapter's delivery port: a stale handle or foreign episode is
        // refused and nothing is written.
        let adapter = enrollment.adapter();
        let stale_handle = CheckedCredential {
            authority_id: authority,
            revision: handle.revision + 1,
        };
        assert_eq!(
            adapter
                .deliver(
                    RecoveryDeliveryRequest {
                        episode: ep.clone(),
                        credential: stale_handle,
                    },
                    &cancel,
                )
                .await,
            RecoveryDeliveryResult::Unavailable(AuthRecoveryReason::BindingInvalidated)
        );
        assert_eq!(
            adapter
                .deliver(
                    RecoveryDeliveryRequest {
                        episode: ep.clone(),
                        credential: handle,
                    },
                    &cancel,
                )
                .await,
            RecoveryDeliveryResult::Delivered
        );
        drop(enrollment);
        assert_eq!(
            adapter
                .deliver(
                    RecoveryDeliveryRequest {
                        episode: ep,
                        credential: handle,
                    },
                    &cancel,
                )
                .await,
            RecoveryDeliveryResult::Unavailable(AuthRecoveryReason::BindingInvalidated)
        );
    }

    #[tokio::test]
    async fn unsupported_routes_fail_delivery_without_touching_material() {
        let sandbox = crate::support::sandbox(
            "command::credential_rotation::auth_recovery_routes::unsupported_routes_fail_delivery_without_touching_material",
        );
        let controller = Arc::new(ExecutionController::default());
        let execution = ExecutionId::new();
        let authority = CredentialAuthorityId(uuid::Uuid::new_v4());
        let enrollment = controller
            .enroll_auth_recovery(AuthRecoveryEnrollmentRequest {
                execution_id: execution.clone(),
                authority_id: authority,
                route: Arc::new(UnsupportedRoute(AuthRecoveryReason::FrozenEnvironment)),
                continuation: ContinuationQualification::Unproven,
                writers: WriterBoundary::AllWritersGated,
            })
            .unwrap();
        // A frozen env route never resolves a handle: nothing is delivered.
        let handle = CheckedCredential {
            authority_id: authority,
            revision: 1,
        };
        let r = enrollment
            .adapter()
            .deliver(
                RecoveryDeliveryRequest {
                    episode: episode(&execution, authority),
                    credential: handle,
                },
                &CancellationToken::new(),
            )
            .await;
        assert_eq!(
            r,
            RecoveryDeliveryResult::Unavailable(AuthRecoveryReason::BindingInvalidated)
        );
        // A provider store whose last-known-good is kept on failure.
        let files = ProviderStoreWatch::store_files(RecoveryAgent::Codex, sandbox.root()).unwrap();
        write(&files[0], "{\"tokens\":\"keep\"}");
        let watch = ProviderStoreWatch::open(authority, files.clone()).unwrap();
        std::fs::remove_file(&files[0]).unwrap();
        std::fs::create_dir_all(&files[0]).unwrap();
        let r = watch
            .check_for_rejection(
                request(
                    &episode(&execution, authority),
                    RejectionCheckMode::RefreshIfNeeded,
                ),
                &CancellationToken::new(),
            )
            .await;
        assert_eq!(r.delivery, RecoveryDeliveryResult::NotAttempted);
        std::fs::remove_dir(&files[0]).unwrap();
        write(&files[0], "{\"tokens\":\"keep\"}");
        let r = watch
            .check_for_rejection(
                request(
                    &episode(&execution, authority),
                    RejectionCheckMode::RereadOnly,
                ),
                &CancellationToken::new(),
            )
            .await;
        assert_eq!(r.verification, PostReadVerification::Unchanged);
        // Nil authorities and duplicate enrollments are refused.
        assert!(controller
            .enroll_auth_recovery(AuthRecoveryEnrollmentRequest {
                execution_id: ExecutionId::new(),
                authority_id: CredentialAuthorityId(uuid::Uuid::nil()),
                route: Arc::new(UnsupportedRoute(AuthRecoveryReason::Unsupported)),
                continuation: ContinuationQualification::Unproven,
                writers: WriterBoundary::AllWritersGated,
            })
            .is_err());
        assert!(controller
            .enroll_auth_recovery(AuthRecoveryEnrollmentRequest {
                execution_id: execution,
                authority_id: authority,
                route: Arc::new(UnsupportedRoute(AuthRecoveryReason::Unsupported)),
                continuation: ContinuationQualification::Unproven,
                writers: WriterBoundary::AllWritersGated,
            })
            .is_err());
    }
}

#[cfg(unix)]
#[tokio::test]
async fn recovery_store_refuses_links_and_fifos_and_pins_the_launch_directory() {
    use awman::command::automation::controller::{ProviderStoreWatch, RecoveryAgent};
    use awman::data::auth_recovery::{
        AuthFailureReason, AuthRecoveryReason, CredentialAuthorityId, RecoveryEpisodeId,
    };
    use awman::data::ids::ExecutionId;
    use awman::engine::credential_refresh::rejection::*;
    use tokio_util::sync::CancellationToken;
    let sandbox = crate::support::sandbox("command::credential_rotation::recovery_store_refuses_links_and_fifos_and_pins_the_launch_directory");
    let base = sandbox.root().join("store");
    std::fs::create_dir_all(base.join(".codex")).unwrap();
    let files = ProviderStoreWatch::store_files(RecoveryAgent::Codex, &base).unwrap();
    std::fs::write(&files[0], "old fixture").unwrap();
    let authority = CredentialAuthorityId(uuid::Uuid::new_v4());
    let watch = ProviderStoreWatch::open(authority, files.clone()).unwrap();
    let request = || RejectionCheckRequest {
        episode: RecoveryEpisodeId {
            episode_id: uuid::Uuid::new_v4(),
            execution_id: ExecutionId::new(),
            stream_generation: 1,
            authority_id: authority,
            workflow_step: None,
        },
        reason: AuthFailureReason::RootAuthBlocked,
        mode: RejectionCheckMode::RereadOnly,
    };
    let outside = sandbox.root().join("outside");
    std::fs::write(&outside, "outside fixture").unwrap();
    std::fs::remove_file(&files[0]).unwrap();
    std::os::unix::fs::symlink(&outside, &files[0]).unwrap();
    let linked = watch
        .check_for_rejection(request(), &CancellationToken::new())
        .await;
    assert_eq!(
        linked.verification,
        PostReadVerification::Unavailable(AuthRecoveryReason::SourceUnreadable)
    );
    std::fs::remove_file(&files[0]).unwrap();
    nix::unistd::mkfifo(
        &files[0],
        nix::sys::stat::Mode::S_IRUSR | nix::sys::stat::Mode::S_IWUSR,
    )
    .unwrap();
    let fifo = tokio::time::timeout(
        std::time::Duration::from_secs(1),
        watch.check_for_rejection(request(), &CancellationToken::new()),
    )
    .await
    .expect("a FIFO must never block the reader");
    assert_eq!(
        fifo.verification,
        PostReadVerification::Unavailable(AuthRecoveryReason::SourceUnreadable)
    );
    std::fs::remove_file(&files[0]).unwrap();
    std::fs::write(&files[0], "old fixture").unwrap();
    std::fs::rename(base.join(".codex"), base.join("pinned")).unwrap();
    std::os::unix::fs::symlink(sandbox.root(), base.join(".codex")).unwrap();
    let pinned = watch
        .check_for_rejection(request(), &CancellationToken::new())
        .await;
    assert_eq!(pinned.verification, PostReadVerification::Unchanged);
    drop(watch);
    sandbox.finish();
}
