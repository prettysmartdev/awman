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
async fn instance_attach_retains_startup_usage_and_context_errors() {
    use awman::command::dispatch::catalogue::CommandCatalogue;
    use awman::command::instance::host::{EngineInstanceHost, HostParts, StartupOpener};
    use awman::command::integrations::IntegrationRegistry;
    use awman::data::frontend_protocol::*;
    use awman::engine::terminal_hub::TerminalHub;
    use std::sync::Arc;
    let s = crate::support::sandbox(
        "frontend::error_fidelity::instance_attach_retains_startup_usage_and_context_errors",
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
    for (kind, context, expected) in [
        (FrontendKindWire::Tui, None, "invalid_flag_value"),
        (
            FrontendKindWire::Web,
            Some(awman::data::ids::LaunchContextId::new()),
            "not_found",
        ),
        (FrontendKindWire::Web, None, "invalid_request"),
    ] {
        let local = kind == FrontendKindWire::Tui;
        let hello = Hello {
            protocol: FRONTEND_SUBPROTOCOL.into(),
            build: "test".into(),
            kind,
            role: FrontendRole::Primary,
            annotations: Default::default(),
            cwd: if local { s.work() } else { Default::default() },
            argv: if local {
                vec!["awman".into(), "--set".into(), "invalid-key=value".into()]
            } else {
                vec![]
            },
            env: if local {
                HelloEnv::from_pairs(s.env().iter().map(|(k, v)| {
                    (
                        k.to_string_lossy().into_owned(),
                        v.to_string_lossy().into_owned(),
                    )
                }))
            } else {
                Default::default()
            },
            term_size: TermSize { cols: 80, rows: 24 },
            stdin_is_tty: false,
            stdout_is_tty: false,
            view: None,
            resume: None,
            launch_context: context,
        };
        let id = host.create_instance(Default::default()).unwrap();
        let (tx, mut rx) = tokio::sync::mpsc::channel(64);
        let error = host
            .attach_frontend(id.clone(), hello, tx)
            .await
            .map(|_| ())
            .expect_err("startup must refuse");
        assert_eq!(error.code(), expected, "{error}");
        assert!(rx.try_recv().is_err(), "refusal sends no Welcome");
        assert!(
            host.get(&id).is_some() == (expected == "invalid_request"),
            "failed startup ends the reservation"
        );
    }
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
