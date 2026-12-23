use super::support::Api;
use crate::support;
use awman::command::daemon_api::keys;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn network_auth_is_required_keys_are_owner_only_and_revocation_is_immediate() {
    let sandbox = support::sandbox(
        "daemon::api::network_auth_is_required_keys_are_owner_only_and_revocation_is_immediate",
    );
    let server = Api::start(&sandbox).await;
    assert_eq!(server.get("/v1/health", Some("invalid-key")).await.0, 200);
    assert_eq!(server.get("/v1/status", None).await.0, 401);
    assert_eq!(server.get("/v1/status", Some("invalid-key")).await.0, 401);
    let created = keys::keys_create(&server.api, "component").unwrap();
    sandbox.redact(&created.key);
    let (code, status) = server.get("/v1/status", Some(&created.key)).await;
    assert_eq!(code, 200, "{status}");
    assert_eq!(status["status"], "ok");
    assert_eq!(status["protocol"]["api"], 1);
    let typed: awman::command::daemon_api::core::StatusResponse =
        serde_json::from_value(status.clone()).unwrap();
    assert_eq!(serde_json::to_value(typed).unwrap(), status);
    assert_eq!(server.get("/v1/keys", Some(&created.key)).await.0, 404);
    assert_eq!(
        server
            .request("POST", "/v1/shutdown", Some(&created.key), None, None)
            .await
            .0,
        404
    );
    assert!(!server.api.runtime.exit_signal().is_cancelled());
    let list = serde_json::to_string(&keys::keys_list(&server.api).unwrap()).unwrap();
    assert!(list.contains(created.id.as_str()));
    assert!(!list.contains(&created.key));
    assert!(keys::keys_delete(&server.api, &created.id).unwrap());
    assert_eq!(server.get("/v1/status", Some(&created.key)).await.0, 401);
    server.shutdown().await;
    sandbox.finish();
}
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn network_visibility_hides_unserved_features_and_malformed_routes_are_bounded() {
    let sandbox = support::sandbox(
        "daemon::api::network_visibility_hides_unserved_features_and_malformed_routes_are_bounded",
    );
    let server = Api::start(&sandbox).await;
    let created = keys::keys_create(&server.api, "reader").unwrap();
    sandbox.redact(&created.key);
    for path in [
        "/v1/worker/commands",
        "/v1/tasks",
        "/v1/keys",
        "/v1/nonexistent",
    ] {
        assert_eq!(server.get(path, Some(&created.key)).await.0, 404, "{path}");
    }
    for path in [
        "/v1/engine/instances?limit=0",
        "/v1/engine/instances?cursor=bad",
    ] {
        assert_eq!(server.get(path, Some(&created.key)).await.0, 400, "{path}");
    }
    server.shutdown().await;
    sandbox.finish();
}

/// Resource routes have one network credential: the API key. Retired grant
/// bearers and socket tickets cannot create a second authentication path.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn resources_accept_only_owner_transport_or_api_keys() {
    let sandbox =
        support::sandbox("daemon::api::resources_accept_only_owner_transport_or_api_keys");
    let server = Api::start(&sandbox).await;
    let owner = server.serve_owner_on_private_address(&sandbox).await;
    let created = keys::keys_create(&server.api, "reader").unwrap();
    sandbox.redact(&created.key);
    for path in ["/v1/status", "/v1/engine/instances", "/v1/terminals"] {
        for credential in [None, Some("awb_retired-grant"), Some("awt_retired-ticket")] {
            assert_eq!(server.get(path, credential).await.0, 401, "{path}");
        }
        assert_eq!(server.get(path, Some(&created.key)).await.0, 200, "{path}");
        assert_eq!(
            server
                .request_at(&owner.base, "GET", path, None, None, None)
                .await
                .0,
            200,
            "{path}",
        );
    }
    // Owner-only management stays hidden from API keys.
    assert_eq!(server.get("/v1/keys", Some(&created.key)).await.0, 404);
    // Deleted endpoints remain absent even for authenticated callers.
    for (method, path) in [
        ("POST", "/v1/browser-links"),
        ("GET", "/v1/browser-links"),
        ("POST", "/v1/browser-links/removed/poll"),
        ("POST", "/v1/browser-links/removed/decision"),
        ("GET", "/v1/browsers"),
        ("DELETE", "/v1/browsers/removed"),
        ("POST", "/v1/browser-tickets"),
        ("POST", "/v1/browser-reauth/challenge"),
        ("POST", "/v1/browser-reauth/complete"),
    ] {
        assert_eq!(
            server
                .request(method, path, Some(&created.key), None, None)
                .await
                .0,
            404,
            "{path}"
        );
        assert_eq!(
            server
                .request_at(&owner.base, method, path, None, None, None)
                .await
                .0,
            404,
            "{path}"
        );
    }
    owner.stop().await;
    server.shutdown().await;
    sandbox.finish();
}

/// Origin never supplies authority. Network fetch provenance remains refused
/// (WI 0156 D2), with hidden routes still hidden; local auth ignores Origin.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn origin_never_grants_authority_or_cors_access() {
    let sandbox = support::sandbox("daemon::api::origin_never_grants_authority_or_cors_access");
    let server = Api::start(&sandbox).await;
    let owner = server.serve_owner_on_private_address(&sandbox).await;
    let created = keys::keys_create(&server.api, "reader").unwrap();
    sandbox.redact(&created.key);
    let client = reqwest::Client::builder().no_proxy().build().unwrap();
    for origin in [
        "https://awman.prettysmart.dev",
        "https://untrusted.invalid",
        "null",
    ] {
        for credential in [None, Some("awb_retired-grant"), Some(created.key.as_str())] {
            for method in ["GET", "HEAD", "OPTIONS"] {
                let mut request = client
                    .request(
                        method.parse().unwrap(),
                        format!("{}/v1/status", server.base),
                    )
                    .header("Origin", origin);
                if let Some(credential) = credential {
                    request = request.bearer_auth(credential);
                }
                let response = request.send().await.unwrap();
                assert_eq!(response.status(), 403, "{origin} {method}");
                assert!(!response
                    .headers()
                    .keys()
                    .any(|h| h.as_str().starts_with("access-control-")));
            }
            assert_eq!(
                server
                    .request("GET", "/v1/keys", credential, Some(origin), None)
                    .await
                    .0,
                404
            );
        }
        assert_eq!(
            server
                .request_at(&owner.base, "GET", "/v1/status", None, Some(origin), None)
                .await
                .0,
            200
        );
    }
    for header in [
        "Sec-Fetch-Site",
        "Sec-Fetch-Mode",
        "Sec-Fetch-Dest",
        "Sec-Fetch-User",
    ] {
        let response = client
            .get(format!("{}/v1/status", server.base))
            .bearer_auth(&created.key)
            .header(header, "same-origin")
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 403, "{header}");
    }
    owner.stop().await;
    server.shutdown().await;
    sandbox.finish();
}

/// The deleted pairing adapter used to own this check, but every transport
/// must continue refusing credential-bearing URLs, even on anonymous health.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn url_credentials_stay_refused_on_local_and_network_routes() {
    let sandbox =
        support::sandbox("daemon::api::url_credentials_stay_refused_on_local_and_network_routes");
    let server = Api::start(&sandbox).await;
    let owner = server.serve_owner_on_private_address(&sandbox).await;
    for query in [
        "token=secret",
        "ticket=secret",
        "access_token=secret",
        "%74oken=secret",
        "ToKeN=secret",
    ] {
        let path = format!("/v1/health?{query}");
        assert_eq!(server.get(&path, None).await.0, 400);
        assert_eq!(
            server
                .request_at(&owner.base, "GET", &path, None, None, None)
                .await
                .0,
            400
        );
    }
    assert_eq!(server.get("/v1/health?unrelated=value", None).await.0, 200);
    owner.stop().await;
    server.shutdown().await;
    sandbox.finish();
}

/// WI 0156 D5: the engine frontend socket refuses a removed web-only hello
/// (`kind: "web"`, a non-null `launch_context`) with a clear
/// `protocol_error` before admission, and still admits an older thin
/// client's hello that carries `"launch_context": null`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_frontend_socket_refuses_retired_web_hellos_and_admits_legacy_thin_clients() {
    use awman::data::frontend_protocol::{
        FRONTEND_SUBPROTOCOL, RETIRED_LAUNCH_CONTEXT, RETIRED_WEB_KIND,
    };
    use futures_util::{SinkExt, StreamExt};
    use tokio_tungstenite::tungstenite::{client::IntoClientRequest, Message};
    let sandbox = support::sandbox(
        "daemon::api::the_frontend_socket_refuses_retired_web_hellos_and_admits_legacy_thin_clients",
    );
    let server = Api::start(&sandbox).await;
    let owner = server.serve_owner_on_private_address(&sandbox).await;
    let host = server.api.runtime.engine_host();
    let env = support::env_snapshot(&sandbox).to_hello_env();
    let hello = |extra: serde_json::Value| {
        let mut hello = serde_json::json!({
            "seq": 1, "type": "hello", "protocol": FRONTEND_SUBPROTOCOL, "build": "old",
            "kind": "cli", "role": "primary", "annotations": {},
            "cwd": sandbox.work(), "argv": ["awman"], "env": env,
            "term_size": {"cols": 80, "rows": 24}, "view": null, "resume": null
        });
        for (key, value) in extra.as_object().unwrap() {
            hello[key] = value.clone();
        }
        hello.to_string()
    };
    // The first text frame the engine answers a hello with.
    let exchange = |text: String| {
        let instance = host.create_instance(Default::default()).unwrap();
        let url = format!(
            "{}/v1/engine/instances/{instance}/frontend",
            owner.base.replacen("http://", "ws://", 1)
        );
        async move {
            let mut request = url.into_client_request().unwrap();
            request.headers_mut().insert(
                "sec-websocket-protocol",
                FRONTEND_SUBPROTOCOL.parse().unwrap(),
            );
            let (mut socket, _) = tokio_tungstenite::connect_async(request).await.unwrap();
            socket.send(Message::Text(text.into())).await.unwrap();
            let reply = tokio::time::timeout(std::time::Duration::from_secs(30), async {
                loop {
                    match socket.next().await {
                        Some(Ok(Message::Text(text))) => {
                            break serde_json::from_str::<serde_json::Value>(&text).unwrap()
                        }
                        Some(Ok(_)) => continue,
                        other => panic!("socket ended without a reply: {other:?}"),
                    }
                }
            })
            .await
            .expect("the engine answers the hello");
            let _ = socket.close(None).await;
            reply
        }
    };
    for (extra, reason) in [
        (serde_json::json!({"kind": "web"}), RETIRED_WEB_KIND),
        (
            serde_json::json!({"kind": "web", "cwd": "", "argv": [], "env": {}}),
            RETIRED_WEB_KIND,
        ),
        (
            serde_json::json!({"launch_context": "lc_0190f0c2c0de7000a000000000000000"}),
            RETIRED_LAUNCH_CONTEXT,
        ),
    ] {
        let reply = exchange(hello(extra.clone())).await;
        assert_eq!(reply["code"], "protocol_error", "{extra}: {reply}");
        assert_eq!(reply["error"], reason, "{extra}: {reply}");
    }
    // An older TUI/CLI thin client still serializes `"launch_context": null`.
    let reply = exchange(hello(serde_json::json!({"launch_context": null}))).await;
    assert_eq!(reply["type"], "welcome", "{reply}");
    assert_eq!(reply["protocol"], FRONTEND_SUBPROTOCOL);
    owner.stop().await;
    server.shutdown().await;
    sandbox.finish();
}

/// The editor answers with the operator's own configuration, so it is
/// owner-only like `/v1/config`, while the task resources stay served. Its
/// reconcile waits behind a save that was queued first.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn squad_task_editor_is_owner_only_and_reconcile_waits_for_a_queued_save() {
    use awman::command::daemon_api::squad;
    use awman::data::squad_task_editor::*;
    let sandbox = support::sandbox(
        "daemon::api::squad_task_editor_is_owner_only_and_reconcile_waits_for_a_queued_save",
    );
    let server = Api::with_config(
        &sandbox,
        serde_json::json!({"overlays":["env(OPERATOR_ONLY)"],
            "daemon":{"features":{"squad":{"enabled":true}},
            "network":{"listeners":{"component":{"features":["engine","squad"]}}}}}),
    )
    .await;
    let created = keys::keys_create(&server.api, "squad").unwrap();
    sandbox.redact(&created.key);
    let (code, tasks) = server.get("/v1/squad/tasks", Some(&created.key)).await;
    assert_eq!(code, 200, "{tasks}");
    for step in ["open", "preview", "save", "reconcile"] {
        let (code, body) = server
            .request(
                "POST",
                &format!("/v1/squad/task-editor/{step}"),
                Some(&created.key),
                None,
                Some(serde_json::json!({"target":{"kind":"new"}})),
            )
            .await;
        assert_eq!(code, 404, "{step}: {body}");
    }

    let api = &server.api;
    let baseline = squad::task_editor_open(
        api,
        squad::TaskEditorOpenRequest {
            target: TaskEditorTarget::New,
        },
    )
    .await
    .unwrap();
    assert_eq!(baseline.inherited_overlays, ["env(OPERATOR_ONLY)"]);
    let draft = |name: &str| {
        let mut candidate = candidate_from_baseline(&baseline);
        candidate.create.as_mut().unwrap().name = name.into();
        candidate.description = Change::Set("queued".into());
        TaskEditorSave {
            save_id: TaskSaveId::new(),
            candidate,
        }
    };
    // `join!` polls in order: the first save holds the mutation gate, the
    // second queues behind it and the probe arrives last.
    let (first, second) = (draft("first"), draft("second"));
    let probe = TaskSaveProbe {
        save_id: second.save_id.clone(),
        target: TaskEditorTarget::New,
    };
    let (first, second, probed) = tokio::join!(
        squad::task_editor_save(api, first),
        squad::task_editor_save(api, second),
        squad::task_editor_reconcile(api, probe),
    );
    assert!(matches!(first.unwrap(), TaskSaveOutcome::Saved { .. }));
    assert!(matches!(second.unwrap(), TaskSaveOutcome::Saved { .. }));
    let probed = probed.unwrap();
    assert!(
        matches!(&probed, TaskSaveReconciliation::Applied { task, .. } if task.name == "second"),
        "{probed:?}"
    );
    server.shutdown().await;
    sandbox.finish();
}
