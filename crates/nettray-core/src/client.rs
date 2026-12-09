// SPDX-License-Identifier: MIT
//! The client side of the daemon socket, shared by the CLI and the tray.
//!
//! Every request uses its own connection: after `state.subscribe` the daemon
//! streams events and no longer accepts requests on that connection.

use std::ffi::OsString;
use std::fmt;
use std::io;
use std::path::PathBuf;
use std::time::Duration;

use serde_json::Value;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::net::UnixStream;
use tokio::time::timeout;

use crate::framing::IpcFramed;
use crate::ipc::{
    DEFAULT_SOCKET_PATH, ErrorCode, ErrorResponse, Event, IPC_VERSION, Request, Response,
};
use crate::state::{STATE_CHANGED_EVENT, StateSnapshot};

/// How long connecting to the socket and sending a request may take.
pub const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);

/// Why a request did not produce a result.
#[derive(Debug)]
pub enum ClientError {
    /// Nothing is listening on the socket, or it cannot be opened.
    DaemonUnreachable,
    /// Connecting, sending or waiting for the response took too long.
    Timeout,
    /// The daemon closed the connection without answering.
    ConnectionClosed,
    /// The daemon answers with another protocol version.
    VersionMismatch {
        daemon: u32,
    },
    /// The response belongs to another request.
    ResponseIdMismatch {
        expected: String,
        actual: String,
    },
    /// The response carries neither a result nor an error.
    EmptyResponse,
    /// The daemon answered with an error; its code and message are kept.
    Daemon(ErrorResponse),
    Io(io::Error),
    Json(serde_json::Error),
}

impl ClientError {
    /// The daemon's error code, when the daemon answered with an error.
    pub fn daemon_code(&self) -> Option<&ErrorCode> {
        match self {
            ClientError::Daemon(error) => Some(&error.code),
            _ => None,
        }
    }

    /// The snake_case code for this error: the daemon's own code, or the
    /// closest protocol code for errors that happened on this side.
    pub fn code(&self) -> ErrorCode {
        match self {
            ClientError::Daemon(error) => error.code.clone(),
            ClientError::DaemonUnreachable => ErrorCode::DaemonUnreachable,
            ClientError::VersionMismatch { .. } => ErrorCode::VersionMismatch,
            _ => ErrorCode::InternalError,
        }
    }
}

impl fmt::Display for ClientError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ClientError::DaemonUnreachable => write!(f, "daemon unreachable"),
            ClientError::Timeout => write!(f, "timed out waiting for the daemon"),
            ClientError::ConnectionClosed => {
                write!(f, "daemon closed the connection without a response")
            }
            ClientError::VersionMismatch { daemon } => write!(
                f,
                "IPC version mismatch: the daemon speaks v{daemon}, this client v{IPC_VERSION}"
            ),
            ClientError::ResponseIdMismatch { expected, actual } => {
                write!(f, "response ID mismatch: expected {expected}, got {actual}")
            }
            ClientError::EmptyResponse => write!(f, "daemon sent an empty response"),
            ClientError::Daemon(error) => write!(f, "{}", error.message),
            ClientError::Io(error) => write!(f, "{error}"),
            ClientError::Json(error) => write!(f, "invalid daemon message: {error}"),
        }
    }
}

impl std::error::Error for ClientError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            ClientError::Io(error) => Some(error),
            ClientError::Json(error) => Some(error),
            _ => None,
        }
    }
}

impl From<io::Error> for ClientError {
    fn from(error: io::Error) -> Self {
        ClientError::Io(error)
    }
}

impl From<serde_json::Error> for ClientError {
    fn from(error: serde_json::Error) -> Self {
        ClientError::Json(error)
    }
}

/// The socket path: the `NETTRAY_SOCK` value when one is given, otherwise
/// the default path.
pub fn socket_path(nettray_sock: Option<OsString>) -> PathBuf {
    nettray_sock
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(DEFAULT_SOCKET_PATH))
}

/// A client for the daemon socket.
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

    /// A client for the socket named by `NETTRAY_SOCK`, or the default one.
    pub fn from_env() -> Self {
        Self::new(socket_path(std::env::var_os("NETTRAY_SOCK")))
    }

    async fn connect(&self) -> Result<UnixStream, ClientError> {
        timeout(CONNECT_TIMEOUT, UnixStream::connect(&self.socket_path))
            .await
            .map_err(|_| ClientError::Timeout)?
            .map_err(|_| ClientError::DaemonUnreachable)
    }

    /// Sends one request on a new connection and returns its result.
    pub async fn request(
        &self,
        request: Request,
        response_timeout: Duration,
    ) -> Result<Value, ClientError> {
        let stream = self.connect().await?;
        exchange(stream, &request, response_timeout).await
    }

    /// Subscribes to state changes and calls `on_snapshot` for each one.
    ///
    /// The daemon responds with a `subscribed` result, then streams an
    /// initial `state_changed` event followed by one event per changed
    /// snapshot. Returns when the connection ends.
    pub async fn subscribe(
        &self,
        mut on_snapshot: impl FnMut(StateSnapshot),
    ) -> Result<(), ClientError> {
        let stream = self.connect().await?;
        let mut transport = IpcFramed::new(stream);
        let request = Request::new("state.subscribe", Value::Null);
        let frame = serde_json::to_string(&request)?;
        timeout(CONNECT_TIMEOUT, transport.write_frame(&frame))
            .await
            .map_err(|_| ClientError::Timeout)??;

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

/// Sends `request` over an open connection and checks the response: same
/// protocol version, same request ID, and a result rather than an error.
pub async fn exchange<S>(
    stream: S,
    request: &Request,
    response_timeout: Duration,
) -> Result<Value, ClientError>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let mut transport = IpcFramed::new(stream);
    let frame = serde_json::to_string(request)?;
    timeout(CONNECT_TIMEOUT, transport.write_frame(&frame))
        .await
        .map_err(|_| ClientError::Timeout)??;

    let frame = timeout(response_timeout, transport.read_frame())
        .await
        .map_err(|_| ClientError::Timeout)??
        .ok_or(ClientError::ConnectionClosed)?;
    let response: Response = serde_json::from_str(&frame)?;

    if response.v != IPC_VERSION {
        return Err(ClientError::VersionMismatch { daemon: response.v });
    }
    if response.id != request.id {
        return Err(ClientError::ResponseIdMismatch {
            expected: request.id.clone(),
            actual: response.id,
        });
    }
    if let Some(error) = response.error {
        return Err(ClientError::Daemon(error));
    }
    response.result.ok_or(ClientError::EmptyResponse)
}

/// Extracts a snapshot from one frame of a subscription.
///
/// Responses (for example the `subscribed` ack), unrelated events and
/// events of another protocol version yield nothing.
pub fn snapshot_from_frame(frame: &str) -> Result<Option<StateSnapshot>, serde_json::Error> {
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
