//! Bounded, sequenced frontend WebSocket transport. Never log frame contents.
use super::error::ApiError;
use crate::{
    command::{daemon_api::DaemonApi, instance::host::EngineInstanceHost},
    data::{
        frontend_protocol::{
            Codec, EngineFrame, FrontendFrame, ProtocolError, FRONTEND_SUBPROTOCOL, MAX_FRAME_BYTES,
        },
        ids::InstanceId,
    },
};
use axum::{
    extract::{
        ws::{Message, WebSocket, WebSocketUpgrade},
        Path, State,
    },
    http::HeaderMap,
    response::{IntoResponse, Response},
};
use std::{sync::Arc, time::Duration};
use tracing::instrument::WithSubscriber;

pub(super) async fn upgrade(
    State(api): State<Arc<DaemonApi>>,
    Path(id): Path<String>,
    axum::Extension(principal): axum::Extension<crate::data::daemon_state::Principal>,
    headers: HeaderMap,
    ws: WebSocketUpgrade,
) -> Response {
    let Ok(id) = InstanceId::parse(&id) else {
        return ApiError::not_found("instance not found").into_response();
    };
    if api.runtime.engine_host().get(&id).is_none() {
        return ApiError::not_found("instance not found").into_response();
    }
    let offered = headers
        .get_all(axum::http::header::SEC_WEBSOCKET_PROTOCOL)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|s| s.split(','))
        .any(|s| s.trim() == FRONTEND_SUBPROTOCOL);
    if !offered {
        return ApiError::invalid_request("frontend WebSockets require awman.frontend.v1")
            .into_response();
    }
    // WI 0045: an API key is never the local owner for project authority.
    let api_key = matches!(
        principal,
        crate::data::daemon_state::Principal::ApiKey { .. }
    );
    let host = api.runtime.engine_host().clone();
    ws.protocols([FRONTEND_SUBPROTOCOL])
        .max_message_size(MAX_FRAME_BYTES)
        .max_frame_size(MAX_FRAME_BYTES)
        .on_upgrade(move |socket| serve_frontend_socket(socket, host, id, api_key))
}
async fn refuse(socket: &mut WebSocket, code: &str, message: &str) {
    refuse_with_exit(socket, code, message, None).await
}

/// A refusal body. `exit_code` is optional and additive: clients that do not
/// know it ignore it, and a client talking to an older daemon defaults to 1.
fn refusal_body(code: &str, message: &str, exit_code: Option<i32>) -> String {
    let mut body = serde_json::json!({"code": code, "error": message});
    if let Some(exit_code) = exit_code {
        body["exit_code"] = exit_code.into();
    }
    body.to_string()
}

async fn refuse_with_exit(
    socket: &mut WebSocket,
    code: &str,
    message: &str,
    exit_code: Option<i32>,
) {
    let _ = socket
        .send(Message::Text(refusal_body(code, message, exit_code).into()))
        .with_subscriber(tracing::subscriber::NoSubscriber::default())
        .await;
    let _ = socket
        .send(Message::Close(None))
        .with_subscriber(tracing::subscriber::NoSubscriber::default())
        .await;
}
pub(super) async fn serve_frontend_socket(
    mut socket: WebSocket,
    host: Arc<EngineInstanceHost>,
    id: InstanceId,
    api_key: bool,
) {
    let mut incoming = Codec::new();
    // Transport libraries trace raw WebSocket payloads at TRACE. Hello
    // carries a process environment, so suppress payload-library diagnostics
    // while polling reads/writes; our own diagnostics contain frame types only.
    let first = tokio::time::timeout(
        Duration::from_secs(5),
        socket
            .recv()
            .with_subscriber(tracing::subscriber::NoSubscriber::default()),
    )
    .await;
    let Ok(Some(Ok(Message::Text(first)))) = first else {
        refuse(&mut socket, "protocol_error", "expected Hello").await;
        return;
    };
    let hello = match incoming.decode::<FrontendFrame>(&first) {
        Ok((_, FrontendFrame::Hello(hello))) => hello,
        // A removed web-only hello field gets its fixed, clear reason.
        Err(ProtocolError::Retired(reason)) => {
            refuse(&mut socket, "protocol_error", reason).await;
            return;
        }
        _ => {
            refuse(&mut socket, "protocol_error", "expected Hello").await;
            return;
        }
    };
    let (tx, mut rx) = tokio::sync::mpsc::channel(4096);
    let session = match host.attach_frontend_for(id, hello, tx, api_key).await {
        Ok(session) => session,
        Err(e) => {
            refuse_with_exit(&mut socket, e.code(), &e.to_string(), e.exit_code()).await;
            return;
        }
    };
    let mut outgoing = Codec::new();
    // Set while a snapshot is on its way to replace state this frontend
    // missed. A frontend that counts its updates would see a gap in the ones
    // queued before that snapshot, so those are not sent. Any other frontend
    // applies them and then takes the snapshot.
    let mut resyncing = false;
    loop {
        tokio::select! {
        biased;
        _ = session.subscription_lagged() => break,
        message = socket.recv().with_subscriber(tracing::subscriber::NoSubscriber::default()) => match message {
                Some(Ok(Message::Text(text))) => match incoming.decode::<FrontendFrame>(&text) {
                    Ok((seq,frame)) => if session.handle(seq,frame).await.is_err() { refuse(&mut socket,"protocol_error","invalid frontend frame").await; break; },
                    Err(_) => { refuse(&mut socket,"protocol_error","invalid frontend frame").await; break; }
                },
                Some(Ok(Message::Ping(_) | Message::Pong(_))) => {},
                _ => break,
            },
            frame = rx.recv() => {
                let Some(frame) = frame else { break };
                match &frame {
                    EngineFrame::Snapshot(_) | EngineFrame::SnapshotChunk { .. } => resyncing = false,
                    EngineFrame::SequencedDelta { .. } if resyncing => continue,
                    _ => {}
                }
                let text = match outgoing.encode(&frame) {
                    Ok(text) => text,
                    // Never end a session over one frame (and never log its
                    // content). An answer goes cut down to fit; any other
                    // frame is dropped and its state resent as a snapshot,
                    // which always fits because it is split into chunks.
                    Err(ProtocolError::Oversized { bytes, .. }) => {
                        tracing::warn!(
                            instance = %session.instance_id,
                            frontend = %session.frontend_id,
                            frame = %frame.kind(),
                            tab = frame.tab_id().map(tracing::field::display),
                            bytes,
                            "engine frame exceeds the frame limit and was not sent"
                        );
                        match frame.without_payload().and_then(|frame| outgoing.encode(&frame).ok()) {
                            Some(text) => text,
                            None => {
                                resyncing = resyncing || session.resync();
                                continue;
                            }
                        }
                    }
                    Err(_) => { refuse(&mut socket,"protocol_error","invalid engine frame").await; break; }
                };
            tokio::select! {
                _ = session.subscription_lagged() => break,
                sent = socket.send(Message::Text(text.into())).with_subscriber(tracing::subscriber::NoSubscriber::default()) => if sent.is_err() { break; },
            }
            }
        }
    }
    session.disconnected();
}

#[cfg(test)]
mod refusal_body_tests {
    use crate::command::error::RelayedError;
    use crate::command::instance::admission::AttachRefusal;

    /// A failed instance start sends its exit class beside `{code, error}`;
    /// every other refusal keeps the original two-field body.
    #[test]
    fn a_failed_start_refusal_carries_its_exit_class() {
        let start = AttachRefusal::StartFailed(RelayedError {
            code: "invalid_flag_value".into(),
            exit_code: 2,
            message: "invalid --set".into(),
            details: None,
        });
        let body: serde_json::Value = serde_json::from_str(&super::refusal_body(
            start.code(),
            &start.to_string(),
            start.exit_code(),
        ))
        .unwrap();
        assert_eq!(body["code"], "invalid_flag_value");
        assert_eq!(body["exit_code"], 2);
        let exists = AttachRefusal::PrimaryExists;
        let body: serde_json::Value = serde_json::from_str(&super::refusal_body(
            exists.code(),
            &exists.to_string(),
            exists.exit_code(),
        ))
        .unwrap();
        assert_eq!(
            body.as_object().unwrap().keys().collect::<Vec<_>>(),
            ["code", "error"]
        );
    }
}
