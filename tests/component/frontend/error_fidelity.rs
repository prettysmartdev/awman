//! Command classification survives the HTTP presentation boundary.
use awman::command::error::{CommandError, RelayedError};
use awman::frontend::api::error::ApiError;
use axum::response::IntoResponse;

#[tokio::test]
async fn remote_codes_and_context_statuses_survive_http_serialization() {
    for (code, exit, status) in [
        ("invalid_flag_value", 2, 400),
        ("not_found", 4, 404),
        ("native_capability_unavailable", 1, 409),
        ("future_remote_code", 2, 500),
    ] {
        let error = CommandError::Relayed(RelayedError {
            code: code.into(),
            message: "retained reason".into(),
            exit_code: exit,
            details: None,
        });
        let response = ApiError::from_command_error(&error).into_response();
        assert_eq!(response.status().as_u16(), status);
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let body: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(body["code"], code);
        assert_eq!(body["error"], "retained reason");
    }
}

#[tokio::test]
async fn instance_attach_retains_startup_usage_errors() {
    use awman::command::dispatch::catalogue::CommandCatalogue;
    use awman::command::instance::host::{EngineInstanceHost, HostParts, StartupOpener};
    use awman::command::integrations::IntegrationRegistry;
    use awman::data::frontend_protocol::*;
    use awman::engine::terminal_hub::TerminalHub;
    use std::sync::Arc;
    let s = crate::support::sandbox(
        "frontend::error_fidelity::instance_attach_retains_startup_usage_errors",
    );
    let host = EngineInstanceHost::new(HostParts {
        hub: Arc::new(TerminalHub::new(Default::default())),
        catalogue: CommandCatalogue::get(),
        registry: IntegrationRegistry::compiled_in(),
        opener: StartupOpener::new(Arc::new(
            awman::command::instance::frontend::PlainPresentation,
        )),
        executor: None,
        build: "test".into(),
    });
    let hello = Hello {
        access: Default::default(),
        protocol: FRONTEND_SUBPROTOCOL.into(),
        build: "test".into(),
        kind: FrontendKindWire::Tui,
        role: FrontendRole::Primary,
        annotations: Default::default(),
        cwd: s.work(),
        argv: vec!["awman".into(), "--set".into(), "invalid-key=value".into()],
        env: HelloEnv::from_pairs(s.env().iter().map(|(k, v)| {
            (
                k.to_string_lossy().into_owned(),
                v.to_string_lossy().into_owned(),
            )
        })),
        term_size: TermSize { cols: 80, rows: 24 },
        stdin_is_tty: false,
        stdout_is_tty: false,
        view: None,
        resume: None,
    };
    let id = host.create_instance(Default::default()).unwrap();
    let (tx, mut rx) = tokio::sync::mpsc::channel(64);
    let error = host
        .attach_frontend(id.clone(), hello, tx)
        .await
        .map(|_| ())
        .expect_err("startup must refuse");
    assert_eq!(error.code(), "invalid_flag_value", "{error}");
    assert!(rx.try_recv().is_err(), "refusal sends no Welcome");
    assert!(
        host.get(&id).is_none(),
        "failed startup ends the reservation"
    );
}

#[test]
fn squad_reverse_conversion_keeps_remote_classification() {
    for code in [
        "invalid_request",
        "native_capability_unavailable",
        "future_remote_code",
    ] {
        let error = CommandError::Relayed(RelayedError {
            code: code.into(),
            exit_code: 2,
            message: "reason".into(),
            details: None,
        });
        let expected = error.http_status();
        let source =
            awman::command::commands::squad::supervisor::SquadStartError::Command(Box::new(error));
        let error = CommandError::from(source);
        assert_eq!(error.code(), code);
        assert_eq!(error.exit_code(), 2);
        assert_eq!(error.http_status(), expected);
        assert_eq!(error.to_string(), "reason");
    }
}

#[tokio::test]
async fn host_settings_structured_report_survives_http_and_relay_completion() {
    let details = serde_json::json!({
        "agent":"codex", "root":".codex", "dimension":"bytes", "limit":4096,
        "observed_bytes":6000, "observed_entries":3, "observations_complete":false,
        "limit_key":"agents.hostSettings.maxBytes", "limit_source":"global",
        "remediation":{"raise_limit":["awman","exec","prompt","--set","agents.hostSettings.overrides.codex.maxBytes=64MiB"]}
    });
    let source = RelayedError {
        code: "host_settings_budget_exceeded".into(),
        message: "copy refused".into(),
        exit_code: 2,
        details: Some(details.clone()),
    };
    let wire = awman::command::instance::relay::command_result_wire(&Err(CommandError::Relayed(
        source.clone(),
    )));
    let wire: awman::data::frontend_protocol::CommandResultWire =
        serde_json::from_value(serde_json::to_value(wire).unwrap()).unwrap();
    assert_eq!(wire.exit_code, 2);
    assert_eq!(wire.error.unwrap().details, Some(details.clone()));
    let response = ApiError::from_command_error(&CommandError::Relayed(source)).into_response();
    assert_eq!(response.status().as_u16(), 409);
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    let body: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(body["code"], "host_settings_budget_exceeded");
    assert_eq!(body["details"], details);
}

/// Exercise the real executable and owner socket in addition to adapter/wire parity.
/// Secure copying reaches budget recovery on Unix; unsupported platforms must
/// preserve their earlier refusal, including when a larger budget is supplied.
#[tokio::test(flavor = "multi_thread")]
async fn host_settings_refusal_and_remedy_match_builtin_and_daemon() {
    use crate::{
        command::project::journeys::World,
        support::{
            self,
            backend::{Backend, BackendKind},
        },
    };
    use awman_test_support::{fixtures::ConfigTree, Exit};
    use serde_json::json;
    let mut bodies = Vec::new();
    for (kind, id) in [
        (
            BackendKind::Builtin,
            "frontend::error_fidelity::host_settings_builtin",
        ),
        (
            BackendKind::Daemon,
            "frontend::error_fidelity::host_settings_daemon",
        ),
    ] {
        let w = World::new(id);
        ConfigTree::new().global(json!({"runtime":{"kind":"docker"},"agents":{"auth":{"refresh":{"enabled":false}},"hostSettings":{"maxBytes":"4KiB"}}})).write(&w.s, None);
        let root = w.s.home().join(".codex/plugins/cache");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("blob"), vec![b'x'; 6000]).unwrap();
        let backend = Backend::start(kind, &w.s).await;
        let mut env = backend.env();
        for key in ["TMPDIR", "TMP", "TEMP"] {
            env.set(key, w.s.root());
        }
        let before = w.docker.calls().len();
        let result = support::awman(&w.s)
            .envs(&env)
            .current_dir(&w.api)
            .args([
                "exec",
                "prompt",
                "--agent",
                "codex",
                "--headless",
                "private-task",
            ])
            .run();
        assert_eq!(
            result.exit,
            Exit::Code(if cfg!(unix) { 2 } else { 1 }),
            "{}{}",
            result.stdout_text(),
            result.stderr_text()
        );
        let diagnostics: Vec<String> = result
            .stderr_text()
            .lines()
            .filter(|line| {
                line.starts_with("awman: codex host settings") || line.starts_with("Observed (")
            })
            .map(str::to_owned)
            .collect();
        assert_eq!(
            diagnostics.len(),
            if cfg!(unix) { 2 } else { 1 },
            "{}{}",
            result.stdout_text(),
            result.stderr_text()
        );
        let body = diagnostics.join("\n");
        if cfg!(unix) {
            assert!(body.contains("4KiB copy limit (agents.hostSettings.maxBytes, global)"));
            assert!(body.contains("Observed (partial; lower bounds): ~/.codex"));
            assert!(body.contains("at least 5.9 KiB"));
        } else {
            assert!(
                body.contains("secure session config copying is unavailable on this platform"),
                "{body}"
            );
            assert!(!body.contains("host_settings_budget_exceeded"));
            assert!(
                !body.contains("--set"),
                "no budget remedy for a platform refusal"
            );
        }
        assert!(!body.contains("private-task"));
        assert!(
            !w.docker.calls().iter().skip(before).any(|call| call
                .argv
                .first()
                .is_some_and(|arg| arg == "run")
                && call.argv.iter().any(|arg| arg == "codex")
                && !call.argv.iter().any(|arg| arg == "--version")),
            "no task may launch before recovery"
        );
        bodies.push(body);
        let fixed = support::awman(&w.s)
            .envs(&env)
            .current_dir(&w.api)
            .args([
                "exec",
                "prompt",
                "--agent",
                "codex",
                "--headless",
                "--set",
                "agents.hostSettings.overrides.codex.maxBytes=64KiB",
                "private-task",
            ])
            .run();
        if cfg!(unix) {
            fixed.assert_success();
        } else {
            assert_eq!(fixed.exit, Exit::Code(1), "{}", fixed.stderr_text());
            assert!(fixed
                .stderr_text()
                .contains("secure session config copying is unavailable on this platform"));
            assert!(
                !w.docker.calls().iter().skip(before).any(|call| call
                    .argv
                    .first()
                    .is_some_and(|arg| arg == "run")
                    && call.argv.iter().any(|arg| arg == "codex")
                    && !call.argv.iter().any(|arg| arg == "--version")),
                "a larger budget must not bypass the platform refusal"
            );
        }
        backend.shutdown().await;
        w.s.finish();
    }
    assert_eq!(bodies[0], bodies[1]);
}
