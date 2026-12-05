// SPDX-License-Identifier: MIT
use clap::{Parser, Subcommand};
use nettray_core::framing::IpcFramed;
use nettray_core::ipc::{
    DEFAULT_SOCKET_PATH, ErrorCode, ErrorResponse, IPC_VERSION, Request, Response,
};
use std::process::ExitCode;
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::net::UnixStream;
use tokio::time::timeout;

#[derive(Parser)]
#[command(name = "nettray")]
#[command(about = "CLI client for nettray daemon")]
struct Cli {
    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand)]
enum Commands {
    /// Get daemon status
    #[command(name = "daemon")]
    Daemon {
        #[command(subcommand)]
        action: DaemonAction,
    },
    /// Get current state
    #[command(name = "state")]
    State,
}

#[derive(Subcommand)]
enum DaemonAction {
    /// Get daemon status
    Status,
}

#[derive(thiserror::Error, Debug)]
enum CliError {
    #[error("Daemon unreachable")]
    DaemonUnreachable,
    #[error("Version mismatch")]
    VersionMismatch,
    #[error("Method not found")]
    MethodNotFound,
    #[error("Invalid parameters")]
    InvalidParams,
    #[error("Internal error")]
    InternalError(String),
    #[error("IO error: {0}")]
    Io(#[from] std::io::Error),
    #[error("JSON error: {0}")]
    Json(#[from] serde_json::Error),
    #[error("Timeout")]
    Timeout,
    #[error("Daemon closed the connection without a response")]
    ConnectionClosed,
    #[error("Response ID mismatch: expected {expected}, got {actual}")]
    ResponseIdMismatch { expected: String, actual: String },
}

impl CliError {
    fn from_daemon_error(err: &ErrorResponse) -> Self {
        match &err.code {
            ErrorCode::DaemonUnreachable => CliError::DaemonUnreachable,
            ErrorCode::VersionMismatch => CliError::VersionMismatch,
            ErrorCode::MethodNotFound => CliError::MethodNotFound,
            ErrorCode::InvalidParams => CliError::InvalidParams,
            _ => CliError::InternalError(err.message.clone()),
        }
    }
}

async fn send_request(request: Request) -> Result<Response, CliError> {
    let socket_path =
        std::env::var("NETTRAY_SOCK").unwrap_or_else(|_| DEFAULT_SOCKET_PATH.to_string());

    let stream = timeout(Duration::from_secs(5), UnixStream::connect(socket_path))
        .await
        .map_err(|_| CliError::Timeout)?
        .map_err(|_| CliError::DaemonUnreachable)?;

    exchange(stream, &request).await
}

async fn exchange<S>(stream: S, request: &Request) -> Result<Response, CliError>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let mut transport = IpcFramed::new(stream);
    let request_frame = serde_json::to_string(request)?;

    timeout(
        Duration::from_secs(5),
        transport.write_frame(&request_frame),
    )
    .await
    .map_err(|_| CliError::Timeout)?
    .map_err(CliError::Io)?;

    let response_frame = timeout(Duration::from_secs(5), transport.read_frame())
        .await
        .map_err(|_| CliError::Timeout)?
        .map_err(CliError::Io)?
        .ok_or(CliError::ConnectionClosed)?;
    let response: Response = serde_json::from_str(&response_frame)?;

    if response.v != IPC_VERSION {
        return Err(CliError::VersionMismatch);
    }
    if response.id != request.id {
        return Err(CliError::ResponseIdMismatch {
            expected: request.id.clone(),
            actual: response.id,
        });
    }
    if let Some(err) = &response.error {
        return Err(CliError::from_daemon_error(err));
    }

    Ok(response)
}

#[tokio::main]
async fn main() -> ExitCode {
    let cli = Cli::parse();

    let result = match cli.command {
        Commands::Daemon { action } => match action {
            DaemonAction::Status => {
                let request = Request::new("daemon.status", serde_json::Value::Null);
                match send_request(request).await {
                    Ok(response) => {
                        if let Some(result) = response.result {
                            println!("{}", serde_json::to_string_pretty(&result).unwrap());
                            0
                        } else if let Some(error) = response.error {
                            eprintln!("Error: {} - {}", error.code, error.message);
                            1
                        } else {
                            eprintln!("Unknown response");
                            1
                        }
                    }
                    Err(CliError::DaemonUnreachable) => {
                        eprintln!("Error: Daemon unreachable");
                        2
                    }
                    Err(e) => {
                        eprintln!("Error: {}", e);
                        1
                    }
                }
            }
        }
        Commands::State => {
            let request = Request::new("state.get", serde_json::Value::Null);
            match send_request(request).await {
                Ok(response) => {
                    if let Some(result) = response.result {
                        println!("{}", serde_json::to_string_pretty(&result).unwrap());
                        0
                    } else if let Some(error) = response.error {
                        eprintln!("Error: {} - {}", error.code, error.message);
                        1
                    } else {
                        eprintln!("Unknown response");
                        1
                    }
                }
                Err(CliError::DaemonUnreachable) => {
                    eprintln!("Error: Daemon unreachable");
                    2
                }
                Err(e) => {
                    eprintln!("Error: {}", e);
                    1
                }
            }
        }
    };

    ExitCode::from(result as u8)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn rejects_a_response_with_a_mismatched_id() {
        let (client, server) = UnixStream::pair().expect("create Unix socket pair");
        let request = Request::new("daemon.status", serde_json::Value::Null);

        let server = tokio::spawn(async move {
            let mut transport = IpcFramed::new(server);
            let request_frame = transport
                .read_frame()
                .await
                .expect("read request")
                .expect("request frame");
            let request: Request = serde_json::from_str(&request_frame).expect("parse request");
            let response = Response::success(
                "different-id".to_string(),
                serde_json::json!({ "method": request.method }),
            );
            let frame = serde_json::to_string(&response).expect("serialize response");
            transport.write_frame(&frame).await.expect("write response");
        });

        let error = exchange(client, &request)
            .await
            .expect_err("mismatched response should fail");
        assert!(matches!(
            error,
            CliError::ResponseIdMismatch { ref expected, ref actual }
                if expected == &request.id && actual == "different-id"
        ));
        server.await.expect("join server");
    }

    #[tokio::test]
    async fn rejects_an_empty_response() {
        let (client, server) = UnixStream::pair().expect("create Unix socket pair");
        let request = Request::new("daemon.status", serde_json::Value::Null);

        let server = tokio::spawn(async move {
            let mut transport = IpcFramed::new(server);
            transport
                .read_frame()
                .await
                .expect("read request")
                .expect("request frame");
        });

        let error = exchange(client, &request)
            .await
            .expect_err("empty response should fail");
        assert!(matches!(error, CliError::ConnectionClosed));
        server.await.expect("join server");
    }
}
