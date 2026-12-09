// SPDX-License-Identifier: MIT
use std::ffi::OsString;
use std::path::PathBuf;
use std::time::Duration;

use nettray_core::client::{Client, ClientError, exchange, snapshot_from_frame, socket_path};
use nettray_core::framing::IpcFramed;
use nettray_core::ipc::{DEFAULT_SOCKET_PATH, ErrorCode, Request, Response};
use nettray_core::types::WifiState;
use serde_json::{Value, json};
use tokio::net::UnixStream;

/// Runs `exchange` against a fake daemon that answers the request with
/// whatever `respond` builds from it (`None`: close without answering).
async fn exchange_with(
    respond: impl FnOnce(Request) -> Option<Value> + Send + 'static,
) -> (Request, Result<Value, ClientError>) {
    let (client, server) = UnixStream::pair().expect("create Unix socket pair");
    let request = Request::new("daemon.status", Value::Null);

    let daemon = tokio::spawn(async move {
        let mut transport = IpcFramed::new(server);
        let frame = transport
            .read_frame()
            .await
            .expect("read request")
            .expect("request frame");
        let request: Request = serde_json::from_str(&frame).expect("parse request");
        if let Some(response) = respond(request) {
            transport
                .write_frame(&response.to_string())
                .await
                .expect("write response");
        }
    });

    let result = exchange(client, &request, Duration::from_secs(5)).await;
    daemon.await.expect("join fake daemon");
    (request, result)
}

fn to_value(response: Response) -> Value {
    serde_json::to_value(response).expect("serialize response")
}

#[tokio::test]
async fn a_result_is_returned() {
    let (_, result) = exchange_with(|request| {
        Some(to_value(Response::success(
            request.id,
            json!({ "status": "running" }),
        )))
    })
    .await;

    assert_eq!(result.expect("result"), json!({ "status": "running" }));
}

#[tokio::test]
async fn a_daemon_error_keeps_its_code_and_message() {
    let (_, result) = exchange_with(|request| {
        Some(to_value(Response::error(
            request.id,
            ErrorCode::InvalidParams,
            "office exists as WireGuard and OpenVPN; specify its kind".to_string(),
        )))
    })
    .await;

    let error = result.expect_err("daemon error");
    assert_eq!(error.daemon_code(), Some(&ErrorCode::InvalidParams));
    assert_eq!(error.code(), ErrorCode::InvalidParams);
    assert_eq!(
        error.to_string(),
        "office exists as WireGuard and OpenVPN; specify its kind"
    );
}

#[tokio::test]
async fn a_response_with_a_mismatched_id_is_rejected() {
    let (request, result) = exchange_with(|_| {
        Some(to_value(Response::success(
            "different-id".to_string(),
            json!({}),
        )))
    })
    .await;

    assert!(matches!(
        result,
        Err(ClientError::ResponseIdMismatch { ref expected, ref actual })
            if expected == &request.id && actual == "different-id"
    ));
}

#[tokio::test]
async fn a_response_of_another_version_is_rejected() {
    let (_, result) = exchange_with(|request| {
        let mut response = to_value(Response::success(request.id, json!({})));
        response["v"] = json!(99);
        Some(response)
    })
    .await;

    let error = result.expect_err("version mismatch");
    assert!(matches!(error, ClientError::VersionMismatch { daemon: 99 }));
    assert_eq!(error.code(), ErrorCode::VersionMismatch);
}

#[tokio::test]
async fn a_response_without_result_or_error_is_rejected() {
    let (_, result) = exchange_with(|request| Some(json!({ "v": 1, "id": request.id }))).await;

    assert!(matches!(result, Err(ClientError::EmptyResponse)));
}

#[tokio::test]
async fn a_closed_connection_without_a_response_is_rejected() {
    let (_, result) = exchange_with(|_| None).await;

    let error = result.expect_err("connection closed");
    assert!(matches!(error, ClientError::ConnectionClosed));
    assert_eq!(error.code(), ErrorCode::InternalError);
}

#[tokio::test]
async fn a_missing_socket_is_daemon_unreachable() {
    let client = Client::new("/nonexistent/nettray/nettray.sock");

    let error = client
        .request(
            Request::new("daemon.status", Value::Null),
            Duration::from_secs(1),
        )
        .await
        .expect_err("no daemon");
    assert!(matches!(error, ClientError::DaemonUnreachable));
    assert_eq!(error.code(), ErrorCode::DaemonUnreachable);
}

#[test]
fn the_socket_path_prefers_nettray_sock() {
    assert_eq!(
        socket_path(Some(OsString::from("/tmp/nettray-test.sock"))),
        PathBuf::from("/tmp/nettray-test.sock")
    );
    assert_eq!(socket_path(None), PathBuf::from(DEFAULT_SOCKET_PATH));
}

fn state_changed_event(revision: u64) -> String {
    json!({
        "v": 1,
        "event": "state_changed",
        "data": {
            "revision": revision,
            "state": {
                "wifi": "Disconnected",
                "wifi_networks": [],
                "wifi_powered": true,
                "wired": { "interfaces": [] },
                "vpns": [],
                "airplane": "Off"
            }
        }
    })
    .to_string()
}

#[test]
fn state_changed_events_yield_snapshots() {
    let snapshot = snapshot_from_frame(&state_changed_event(7))
        .expect("valid event")
        .expect("state_changed event yields a snapshot");
    assert_eq!(snapshot.revision, 7);
    assert_eq!(snapshot.state.wifi, WifiState::Disconnected);
}

#[test]
fn subscription_responses_are_ignored() {
    let ack = json!({
        "v": 1,
        "id": "some-id",
        "result": { "result": "subscribed" }
    })
    .to_string();
    assert_eq!(snapshot_from_frame(&ack).expect("valid frame"), None);
}

#[test]
fn unknown_events_are_ignored() {
    let event = json!({ "v": 1, "event": "something_else", "data": {} }).to_string();
    assert_eq!(snapshot_from_frame(&event).expect("valid frame"), None);
}

#[test]
fn stale_event_versions_are_ignored() {
    let event = json!({
        "v": 99,
        "event": "state_changed",
        "data": { "revision": 1, "state": {} }
    })
    .to_string();
    assert_eq!(snapshot_from_frame(&event).expect("valid frame"), None);
}

#[test]
fn malformed_frames_are_rejected() {
    assert!(snapshot_from_frame("{not json").is_err());
}
