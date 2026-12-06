// SPDX-License-Identifier: MIT
use clap::{Parser, Subcommand};
use nettray_core::framing::IpcFramed;
use nettray_core::ipc::{
    DEFAULT_SOCKET_PATH, ErrorCode, ErrorResponse, IPC_VERSION, Request, Response,
};
use std::io::Write as _;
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
    /// Control airplane mode
    #[command(name = "airplane")]
    Airplane {
        #[command(subcommand)]
        action: AirplaneAction,
    },
    #[command(name = "wired")]
    Wired {
        #[command(subcommand)]
        action: WiredAction,
    },
    #[command(name = "wifi")]
    Wifi {
        #[command(subcommand)]
        action: WifiAction,
    },
    #[command(name = "vpn")]
    Vpn {
        #[command(subcommand)]
        action: VpnAction,
    },
}

#[derive(Subcommand)]
enum VpnAction {
    /// Bring a VPN profile up
    Up {
        #[arg(value_name = "PROFILE")]
        profile: String,
        /// Read one username line, then one password (no echo) from stdin
        #[arg(long)]
        auth_stdin: bool,
    },
    /// Take a VPN profile down
    Down {
        #[arg(value_name = "PROFILE")]
        profile: String,
    },
    /// Get VPN profile status
    Status,
}

#[derive(Subcommand)]
enum DaemonAction {
    /// Get daemon status
    Status,
}

#[derive(Subcommand)]
enum AirplaneAction {
    /// Turn airplane mode on
    On,
    /// Turn airplane mode off
    Off,
    /// Toggle aiplane mode
    Toggle,
    /// Get airplane mode status
    Status,
}

#[derive(clap::ValueEnum, Debug, Clone)]
enum PowerState {
    On,
    Off,
}

#[derive(Subcommand)]
enum WifiAction {
    /// Scan for Wi-Fi networks and return their current status
    Scan,
    /// Connect to a Wi-Fi network
    Connect {
        ssid: String,
        #[arg(long)]
        passphrase_stdin: bool,
        #[arg(long, default_value_t = 30)]
        wait: u64,
    },
    /// Disconnect from the current Wi-Fi network
    Disconnect,
    /// Scan and join the strongest known network in range
    Autoconnect,
    /// Power the Wi-Fi radio on or off
    Power {
        #[arg(value_enum)]
        state: PowerState,
    },
}

#[derive(Subcommand)]
enum WiredAction {
    /// Get wired interface status
    Status,
    /// Bring a specific interface up
    Up {
        #[arg(value_name = "INTERFACE")]
        interface: String,
    },
    /// Bring a specific interface down
    Down {
        #[arg(value_name = "INTERFACE")]
        interface: String,
    },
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
    #[error("Credential required")]
    CredentialRequired,
    #[error("Unsupported network security")]
    UnsupportedSecurity,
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
            ErrorCode::CredentialRequired => CliError::CredentialRequired,
            ErrorCode::UnsupportedSecurity => CliError::UnsupportedSecurity,
            _ => CliError::InternalError(err.message.clone()),
        }
    }
}

async fn send_request(request: Request) -> Result<Response, CliError> {
    send_request_with_timeout(request, Duration::from_secs(5)).await
}

async fn send_request_with_timeout(
    request: Request,
    response_timeout: Duration,
) -> Result<Response, CliError> {
    let socket_path =
        std::env::var("NETTRAY_SOCK").unwrap_or_else(|_| DEFAULT_SOCKET_PATH.to_string());

    let stream = timeout(Duration::from_secs(5), UnixStream::connect(socket_path))
        .await
        .map_err(|_| CliError::Timeout)?
        .map_err(|_| CliError::DaemonUnreachable)?;

    exchange(stream, &request, response_timeout).await
}

async fn exchange<S>(
    stream: S,
    request: &Request,
    response_timeout: Duration,
) -> Result<Response, CliError>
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

    let response_frame = timeout(response_timeout, transport.read_frame())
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
        },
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
        Commands::Airplane { action } => match action {
            AirplaneAction::On => {
                let request = Request::new("airplane.on", serde_json::Value::Null);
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
            AirplaneAction::Off => {
                let request = Request::new("airplane.off", serde_json::Value::Null);
                match send_request(request).await {
                    Ok(response) => {
                        if let Some(result) = response.result {
                            println!("{}", serde_json::to_string_pretty(&result).unwrap());
                            0
                        } else if let Some(error) = response.error {
                            eprintln!("Error: {} - {}", error.code, error.message);
                            1
                        } else {
                            eprintln!("Unkown response");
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
            AirplaneAction::Toggle => {
                let request = Request::new("airplane.toggle", serde_json::Value::Null);
                match send_request(request).await {
                    Ok(response) => {
                        if let Some(result) = response.result {
                            println!("{}", serde_json::to_string_pretty(&result).unwrap());
                            0
                        } else if let Some(error) = response.error {
                            eprintln!("Error: {} - {}", error.code, error.message);
                            1
                        } else {
                            eprintln!("Unkown response");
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
            AirplaneAction::Status => {
                let request = Request::new("airplane.status", serde_json::Value::Null);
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
        },
        Commands::Wired { action } => match action {
            WiredAction::Status => {
                request_exit_code(Request::new("wired.status", serde_json::Value::Null)).await
            }
            WiredAction::Up { interface } => {
                request_exit_code(Request::new(
                    "wired.toggle",
                    serde_json::json!({"interface": interface, "enabled": true}),
                ))
                .await
            }
            WiredAction::Down { interface } => {
                request_exit_code(Request::new(
                    "wired.toggle",
                    serde_json::json!({"interface": interface, "enabled": false}),
                ))
                .await
            }
        },
        Commands::Wifi { action } => match action {
            WifiAction::Scan => {
                request_exit_code_with_timeout(
                    Request::new("wifi.scan", serde_json::Value::Null),
                    Duration::from_secs(30),
                )
                .await
            }
            WifiAction::Disconnect => {
                request_exit_code(Request::new("wifi.disconnect", serde_json::Value::Null)).await
            }
            WifiAction::Autoconnect => {
                request_exit_code_with_timeout(
                    Request::new("wifi.autoconnect", serde_json::Value::Null),
                    Duration::from_secs(120),
                )
                .await
            }
            WifiAction::Power { state } => {
                let enabled = matches!(state, PowerState::On);
                request_exit_code(Request::new(
                    "wifi.power",
                    serde_json::json!({ "enabled": enabled }),
                ))
                .await
            }
            WifiAction::Connect {
                ssid,
                passphrase_stdin,
                wait,
            } => connect_wifi(ssid, passphrase_stdin, wait).await,
        },
        Commands::Vpn { action } => match action {
            VpnAction::Status => {
                request_exit_code(Request::new("vpn.status", serde_json::Value::Null)).await
            }
            VpnAction::Up {
                profile,
                auth_stdin,
            } => vpn_up(&profile, auth_stdin, json).await,
            VpnAction::Down { profile } => {
                request_exit_code_with_timeout(
                    Request::new("vpn.down", serde_json::json!({ "profile": profile })),
                    Duration::from_secs(30),
                    json,
                    render_vpns,
                )
                .await
            }
        },
    };

    ExitCode::from(result as u8)
}

/// Brings a VPN profile up, prompting for credentials when the daemon
/// reports the profile requires authentication.
async fn vpn_up(profile: &str, auth_stdin: bool, json: bool) -> u8 {
    let mut params = serde_json::json!({ "profile": profile });
    if auth_stdin {
        match read_vpn_credentials() {
            Ok((username, password)) => {
                params["username"] = serde_json::json!(username);
                params["password"] = serde_json::json!(password);
            }
            Err(error) => {
                eprintln!("Error: {}", error);
                return 1;
            }
        }
    }

    let request = Request::new("vpn.up", params);
    match send_request_with_timeout(request, Duration::from_secs(35)).await {
        Ok(response) => finish(response, json, render_vpns),
        Err(CliError::CredentialRequired) => {
            // Auth profile: prompt and retry with credentials.
            match read_vpn_credentials() {
                Ok((username, password)) => {
                    let request = Request::new(
                        "vpn.up",
                        serde_json::json!({
                            "profile": profile,
                            "username": username,
                            "password": password,
                        }),
                    );
                    match send_request_with_timeout(request, Duration::from_secs(35)).await {
                        Ok(response) => finish(response, json, render_vpns),
                        Err(error) => print_cli_error(json, &error),
                    }
                }
                Err(error) => {
                    eprintln!("Error: {}", error);
                    1
                }
            }
        }
        Err(error) => print_cli_error(json, &error),
    }
}

/// Reads VPN auth credentials: one username line, then one password line
/// (no echo). Credentials never appear on the command line.
fn read_vpn_credentials() -> Result<(String, String), std::io::Error> {
    print!("Username: ");
    std::io::stdout().flush()?;
    let mut username = String::new();
    std::io::stdin().read_line(&mut username)?;
    let username = username.trim().to_string();

    let password = rpassword::prompt_password("Password: ")?;
    let password = password.trim().to_string();

    if username.is_empty() || password.is_empty() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "username and password must not be empty",
        ));
    }
    Ok((username, password))
}

async fn connect_wifi(ssid: String, passphrase_stdin: bool, wait: u64) -> u8 {
    let request = Request::new("wifi.connect", serde_json::json!({ "ssid": ssid }));
    match send_request_with_timeout(request, Duration::from_secs(wait)).await {
        Ok(response) => print_response(response),
        Err(CliError::CredentialRequired) => {
            let passphrase = match read_passphrase(&ssid, passphrase_stdin) {
                Ok(passphrase) => passphrase,
                Err(error) => {
                    eprintln!("Error: {}", error);
                    return 1;
                }
            };

            let request = Request::new(
                "wifi.connect",
                serde_json::json!({ "ssid": ssid, "passphrase": passphrase }),
            );
            match send_request_with_timeout(request, Duration::from_secs(wait)).await {
                Ok(response) => print_response(response),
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

fn print_response(response: Response) -> u8 {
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

fn read_passphrase(ssid: &str, from_stdin: bool) -> Result<String, std::io::Error> {
    let passphrase = if from_stdin {
        let mut passphrase = String::new();
        std::io::stdin().read_line(&mut passphrase)?;
        if passphrase.ends_with('\n') {
            passphrase.pop();
            if passphrase.ends_with('\r') {
                passphrase.pop();
            }
        }
        passphrase
    } else {
        rpassword::prompt_password(format!("Passphrase for {ssid}: "))?
    };

    if passphrase.is_empty() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "passphrase must not be empty",
        ));
    }

    Ok(passphrase)
}

async fn request_exit_code(request: Request) -> u8 {
    request_exit_code_with_timeout(request, Duration::from_secs(5)).await
}

async fn request_exit_code_with_timeout(request: Request, response_timeout: Duration) -> u8 {
    match send_request_with_timeout(request, response_timeout).await {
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

        let error = exchange(client, &request, Duration::from_secs(5))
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

        let error = exchange(client, &request, Duration::from_secs(5))
            .await
            .expect_err("empty response should fail");
        assert!(matches!(error, CliError::ConnectionClosed));
        server.await.expect("join server");
    }
}
