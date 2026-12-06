// SPDX-License-Identifier: MIT
use std::io;
use std::path::PathBuf;
use std::time::Duration;

use nettray_core::framing::IpcFramed;
use nettray_core::ipc::{DEFAULT_SOCKET_PATH, Event, IPC_VERSION, Request, Response};
use nettray_core::state::{STATE_CHANGED_EVENT, StateSnapshot};
use serde_json::Value;
use tokio::net::UnixStream;
use tokio::time::timeout;

const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Debug, thiserror::Error)]
pub enum ClientError {
    #[error("daemon unreachable")]
    DaemonUnreachable,
    #[error("timed out waiting for a daemon response")]
    Timeout,
    #[error("daemon connection closed")]
    ConnectionClosed,
    #[error("IPC version mismatch")]
    VersionMismatch,
    #[error("response id mismatch")]
    ResponseIdMismatch,
    #[error("daemon reported {code}: {message}")]
    Daemon { code: String, message: String },
    #[error(transparent)]
    Io(#[from] io::Error),
    #[error(transparent)]
    Json(#[from] serde_json::Error),
}

impl ClientError {
    /// Whether the daemon answered with the given snake_case error code.
    pub fn is_daemon_code(&self, code: &str) -> bool {
        matches!(self, ClientError::Daemon { code: actual, .. } if actual == code)
    }
}

pub fn socket_path() -> PathBuf {
    std::env::var("NETTRAY_SOCK")
        .map(PathBuf::from)
        .unwrap_or_else(|_| PathBuf::from(DEFAULT_SOCKET_PATH))
}

/// A small client for one-shot requests over the nettray UDS socket.
///
/// Every request uses its own connection: after `state.subscribe` the daemon
/// streams events and no longer accepts requests on that connection.
#[derive(Debug, Clone)]
pub struct Client {
    socket_path: PathBuf,
}

impl Client {
    pub fn new(socket_path: impl Into<PathBuf>) -> Self {
        Self {
            socket_path: socket_path.into(),
        }
    }

    pub async fn request(
        &self,
        request: Request,
        response_timeout: Duration,
    ) -> Result<Response, ClientError> {
        let stream = timeout(CONNECT_TIMEOUT, UnixStream::connect(&self.socket_path))
            .await
            .map_err(|_| ClientError::Timeout)?
            .map_err(|_| ClientError::DaemonUnreachable)?;

        let mut transport = IpcFramed::new(stream);
        let frame = serde_json::to_string(&request)?;

        timeout(CONNECT_TIMEOUT, transport.write_frame(&frame))
            .await
            .map_err(|_| ClientError::Timeout)?
            .map_err(ClientError::Io)?;

        let response_frame = timeout(response_timeout, transport.read_frame())
            .await
            .map_err(|_| ClientError::Timeout)?
            .map_err(ClientError::Io)?
            .ok_or(ClientError::ConnectionClosed)?;

        let response: Response = serde_json::from_str(&response_frame)?;

        if response.v != IPC_VERSION {
            return Err(ClientError::VersionMismatch);
        }
        if response.id != request.id {
            return Err(ClientError::ResponseIdMismatch);
        }
        if let Some(error) = response.error {
            return Err(ClientError::Daemon {
                code: error.code.to_string(),
                message: error.message,
            });
        }

        Ok(response)
    }

    /// Subscribe to daemon state changes.
    ///
    /// The daemon responds with a `subscribed` result, then streams an initial
    /// `state_changed` event followed by one event per changed snapshot. The
    /// connection stays open until the daemon drops it or the socket errors.
    pub async fn subscribe(
        &self,
        mut on_snapshot: impl FnMut(StateSnapshot),
    ) -> Result<(), ClientError> {
        let stream = UnixStream::connect(&self.socket_path)
            .await
            .map_err(|_| ClientError::DaemonUnreachable)?;

        let mut transport = IpcFramed::new(stream);
        let request = Request::new("state.subscribe", Value::Null);
        let frame = serde_json::to_string(&request)?;
        transport.write_frame(&frame).await?;

        loop {
            let frame = transport
                .read_frame()
                .await?
                .ok_or(ClientError::ConnectionClosed)?;
            if let Some(snapshot) = snapshot_from_frame(&frame)? {
                on_snapshot(snapshot);
            }
        }
    }
}

/// Extracts a snapshot from one incoming frame.
///
/// Responses (for example the `subscribed` ack) and unrelated events are
/// ignored; only valid `state_changed` events yield a snapshot.
fn snapshot_from_frame(frame: &str) -> Result<Option<StateSnapshot>, serde_json::Error> {
    let value: Value = serde_json::from_str(frame)?;
    if value.get("event").is_none() {
        return Ok(None);
    }

    let event: Event = serde_json::from_value(value)?;
    if event.v != IPC_VERSION || event.event != STATE_CHANGED_EVENT {
        return Ok(None);
    }

    Ok(Some(serde_json::from_value(event.data)?))
}

#[cfg(test)]
mod tests {
    use super::*;
    use nettray_core::types::WifiState;

    fn state_changed_event(revision: u64) -> String {
        serde_json::json!({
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
        let ack = serde_json::json!({
            "v": 1,
            "id": "some-id",
            "result": { "result": "subscribed" }
        })
        .to_string();
        assert_eq!(snapshot_from_frame(&ack).expect("valid frame"), None);
    }

    #[test]
    fn unknown_events_are_ignored() {
        let event = serde_json::json!({
            "v": 1,
            "event": "something_else",
            "data": {}
        })
        .to_string();
        assert_eq!(snapshot_from_frame(&event).expect("valid frame"), None);
    }

    #[test]
    fn stale_event_versions_are_ignored() {
        let event = serde_json::json!({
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

    #[test]
    fn daemon_error_codes_are_recognizable() {
        let error = ClientError::Daemon {
            code: "credential_required".to_string(),
            message: "passphrase required".to_string(),
        };
        assert!(error.is_daemon_code("credential_required"));
        assert!(!error.is_daemon_code("internal_error"));
    }

    #[test]
    fn socket_path_prefers_the_environment_override() {
        // The helper is only exercised indirectly here: the default must be
        // the documented socket path when NETTRAY_SOCK is unset in tests.
        // An explicitly set override wins over the default.
        unsafe { std::env::set_var("NETTRAY_SOCK", "/tmp/nettray-test.sock") };
        assert_eq!(socket_path(), PathBuf::from("/tmp/nettray-test.sock"));
        unsafe { std::env::remove_var("NETTRAY_SOCK") };
    }
}
