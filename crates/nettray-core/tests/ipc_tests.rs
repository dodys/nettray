// SPDX-License-Identifier: MIT
use nettray_core::ipc::{ErrorCode, Event, IPC_VERSION, Request, Response};

#[test]
fn test_request_creation() {
    let req = Request::new("daemon.status", serde_json::Value::Null);
    assert_eq!(req.v, IPC_VERSION);
    assert_eq!(req.method, "daemon.status");
    assert!(!req.id.is_empty());
}

#[test]
fn test_response_success() {
    let resp = Response::success("test-id".to_string(), serde_json::json!({"status": "ok"}));
    assert_eq!(resp.v, 1);
    assert_eq!(resp.id, "test-id");
    assert!(resp.result.is_some());
    assert!(resp.error.is_none());
}

#[test]
fn test_response_error() {
    let resp = Response::error(
        "test-id".to_string(),
        ErrorCode::MethodNotFound,
        "Unknown method".to_string(),
    );
    assert_eq!(resp.v, 1);
    assert_eq!(resp.id, "test-id");
    assert!(resp.result.is_none());
    assert!(resp.error.is_some());
}

#[test]
fn test_error_code_display() {
    assert_eq!(
        ErrorCode::DaemonUnreachable.to_string(),
        "daemon_unreachable"
    );
    assert_eq!(ErrorCode::VersionMismatch.to_string(), "version_mismatch");
    assert_eq!(ErrorCode::MethodNotFound.to_string(), "method_not_found");
    assert_eq!(ErrorCode::InvalidParams.to_string(), "invalid_params");
    assert_eq!(ErrorCode::InternalError.to_string(), "internal_error");
}

#[test]
fn test_error_code_uses_machine_readable_serialization() {
    for (code, expected) in [
        (ErrorCode::DaemonUnreachable, "daemon_unreachable"),
        (ErrorCode::VersionMismatch, "version_mismatch"),
        (ErrorCode::MethodNotFound, "method_not_found"),
        (ErrorCode::InvalidParams, "invalid_params"),
        (ErrorCode::CredentialRequired, "credential_required"),
        (ErrorCode::UnsupportedSecurity, "unsupported_security"),
        (ErrorCode::InternalError, "internal_error"),
    ] {
        let json = serde_json::to_string(&code).unwrap();
        assert_eq!(json, format!("\"{expected}\""));
        let decoded: ErrorCode = serde_json::from_str(&json).unwrap();
        assert_eq!(decoded, code);
    }
}

#[test]
fn test_event_creation() {
    let event = Event::new("state_changed", serde_json::json!({"state": "connected"}));
    assert_eq!(event.v, IPC_VERSION);
    assert_eq!(event.event, "state_changed");
}
