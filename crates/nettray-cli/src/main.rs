// SPDX-License-Identifier: MIT
use clap::{CommandFactory as _, Parser, Subcommand};
use nettray_core::client::{Client, ClientError};
use nettray_core::ipc::{ErrorCode, Request};
use std::io::Write as _;
use std::process::ExitCode;
use std::time::Duration;

mod launch;

#[derive(Parser)]
#[command(name = "nettray")]
#[command(about = "Control the nettray daemon, or start it or the tray")]
struct Cli {
    #[command(subcommand)]
    command: Option<Commands>,
    /// Run the daemon (normally started by systemd)
    #[arg(long, exclusive = true)]
    daemon: bool,
    /// Run the system tray
    #[arg(long, exclusive = true)]
    tray: bool,
    /// Print raw daemon payloads as single-line JSON; errors become JSON
    /// objects on stderr. Default output is human-readable.
    #[arg(long, global = true)]
    json: bool,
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
        /// The profile's kind; needed only when a WireGuard and an OpenVPN
        /// profile share the name
        #[arg(long, value_enum)]
        kind: Option<VpnKindArg>,
        /// Read one username line, then one password (no echo) from stdin
        #[arg(long)]
        auth_stdin: bool,
    },
    /// Take a VPN profile down
    Down {
        #[arg(value_name = "PROFILE")]
        profile: String,
        /// The profile's kind; needed only when a WireGuard and an OpenVPN
        /// profile share the name
        #[arg(long, value_enum)]
        kind: Option<VpnKindArg>,
    },
    /// Get VPN profile status
    Status,
}

#[derive(clap::ValueEnum, Debug, Clone, Copy)]
enum VpnKindArg {
    Wireguard,
    Openvpn,
}

impl From<VpnKindArg> for nettray_core::types::VpnKind {
    fn from(kind: VpnKindArg) -> Self {
        match kind {
            VpnKindArg::Wireguard => nettray_core::types::VpnKind::WireGuard,
            VpnKindArg::Openvpn => nettray_core::types::VpnKind::OpenVPN,
        }
    }
}

/// `vpn.up` / `vpn.down` parameters: the profile, plus its kind if given.
fn vpn_params(profile: &str, kind: Option<VpnKindArg>) -> serde_json::Value {
    let mut params = serde_json::json!({ "profile": profile });
    if let Some(kind) = kind {
        params["kind"] = serde_json::json!(nettray_core::types::VpnKind::from(kind));
    }
    params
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
    /// Toggle airplane mode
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
    /// List the saved Wi-Fi networks, in range or not
    Known,
    /// Forget a saved Wi-Fi network
    ///
    /// Its passphrase and settings are deleted, and it is disconnected if
    /// connected.
    Forget {
        ssid: String,
        /// Which one, when the name is saved with more than one security
        #[arg(long, value_enum)]
        security: Option<SecurityArg>,
    },
}

#[derive(clap::ValueEnum, Debug, Clone, Copy)]
enum SecurityArg {
    Open,
    Psk,
    #[value(name = "8021x")]
    Wpa8021x,
    Hotspot,
}

impl From<SecurityArg> for nettray_core::types::KnownWifiSecurity {
    fn from(security: SecurityArg) -> Self {
        match security {
            SecurityArg::Open => Self::Open,
            SecurityArg::Psk => Self::Psk,
            SecurityArg::Wpa8021x => Self::Wpa8021x,
            SecurityArg::Hotspot => Self::Hotspot,
        }
    }
}

/// `wifi.forget` parameters: the SSID, plus its security if given.
fn forget_params(ssid: &str, security: Option<SecurityArg>) -> serde_json::Value {
    let mut params = serde_json::json!({ "ssid": ssid });
    if let Some(security) = security {
        params["security"] =
            serde_json::json!(nettray_core::types::KnownWifiSecurity::from(security));
    }
    params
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

const DEFAULT_TIMEOUT: Duration = Duration::from_secs(5);

/// Sends one request to the daemon named by `NETTRAY_SOCK` (or the default
/// socket) and returns its result.
async fn send_request(
    request: Request,
    response_timeout: Duration,
) -> Result<serde_json::Value, ClientError> {
    Client::from_env().request(request, response_timeout).await
}

/// Whether the daemon asked for credentials before it can go on.
fn needs_credentials(error: &ClientError) -> bool {
    error.daemon_code() == Some(&ErrorCode::CredentialRequired)
}

/// Exit code for arguments clap rejects (`2` already means the daemon is
/// unreachable).
const EXIT_BAD_ARGS: u8 = 3;

/// What the command line asks for.
enum Mode {
    Daemon,
    Tray,
    Command { command: Commands, json: bool },
}

/// Turns parsed arguments into a mode. `--daemon`/`--tray` with a
/// subcommand, or neither of them nor a subcommand, is rejected like any
/// bad argument.
fn mode(cli: Cli) -> Result<Mode, clap::Error> {
    if (cli.daemon || cli.tray) && cli.command.is_some() {
        return Err(Cli::command().error(
            clap::error::ErrorKind::ArgumentConflict,
            "--daemon and --tray cannot be used with a subcommand",
        ));
    }
    if cli.daemon {
        return Ok(Mode::Daemon);
    }
    if cli.tray {
        return Ok(Mode::Tray);
    }
    match cli.command {
        Some(command) => Ok(Mode::Command {
            command,
            json: cli.json,
        }),
        None => Err(Cli::command().error(
            clap::error::ErrorKind::MissingSubcommand,
            "a subcommand, --daemon or --tray is required",
        )),
    }
}

/// Parses the command line; `--help` and `--version` print and exit 0,
/// rejected arguments print and exit `EXIT_BAD_ARGS`.
fn parse_args() -> Result<Mode, ExitCode> {
    Cli::try_parse().and_then(mode).map_err(|error| {
        let _ = error.print();
        if error.use_stderr() {
            ExitCode::from(EXIT_BAD_ARGS)
        } else {
            ExitCode::SUCCESS
        }
    })
}

/// Replaces this process with `binary`; returns only when that fails.
fn run(binary: &str) -> ExitCode {
    eprintln!("Error: {}", launch::exec(binary));
    ExitCode::FAILURE
}

#[tokio::main]
async fn main() -> ExitCode {
    let (command, json) = match parse_args() {
        Ok(Mode::Daemon) => return run("nettray-daemon"),
        Ok(Mode::Tray) => return run("nettray-tray"),
        Ok(Mode::Command { command, json }) => (command, json),
        Err(code) => return code,
    };

    let result = match command {
        Commands::Daemon { action } => match action {
            DaemonAction::Status => {
                request_fmt(
                    Request::new("daemon.status", serde_json::Value::Null),
                    DEFAULT_TIMEOUT,
                    json,
                    render_daemon_status,
                )
                .await
            }
        },
        Commands::State => {
            request_fmt(
                Request::new("state.get", serde_json::Value::Null),
                DEFAULT_TIMEOUT,
                json,
                render_state,
            )
            .await
        }
        Commands::Airplane { action } => match action {
            AirplaneAction::On => {
                request_fmt(
                    Request::new("airplane.on", serde_json::Value::Null),
                    DEFAULT_TIMEOUT,
                    json,
                    |_| "Airplane mode on".to_string(),
                )
                .await
            }
            AirplaneAction::Off => {
                request_fmt(
                    Request::new("airplane.off", serde_json::Value::Null),
                    DEFAULT_TIMEOUT,
                    json,
                    |_| "Airplane mode off".to_string(),
                )
                .await
            }
            AirplaneAction::Toggle => {
                request_fmt(
                    Request::new("airplane.toggle", serde_json::Value::Null),
                    DEFAULT_TIMEOUT,
                    json,
                    |_| "Airplane mode toggled".to_string(),
                )
                .await
            }
            AirplaneAction::Status => {
                request_fmt(
                    Request::new("airplane.status", serde_json::Value::Null),
                    DEFAULT_TIMEOUT,
                    json,
                    render_airplane,
                )
                .await
            }
        },
        Commands::Wired { action } => match action {
            WiredAction::Status => {
                request_fmt(
                    Request::new("wired.status", serde_json::Value::Null),
                    DEFAULT_TIMEOUT,
                    json,
                    render_wired_state,
                )
                .await
            }
            WiredAction::Up { interface } => {
                request_fmt(
                    Request::new(
                        "wired.toggle",
                        serde_json::json!({"interface": interface, "enabled": true}),
                    ),
                    DEFAULT_TIMEOUT,
                    json,
                    move |_| format!("Wired {interface} up"),
                )
                .await
            }
            WiredAction::Down { interface } => {
                request_fmt(
                    Request::new(
                        "wired.toggle",
                        serde_json::json!({"interface": interface, "enabled": false}),
                    ),
                    DEFAULT_TIMEOUT,
                    json,
                    move |_| format!("Wired {interface} down"),
                )
                .await
            }
        },
        Commands::Wifi { action } => match action {
            WifiAction::Scan => {
                request_fmt(
                    Request::new("wifi.scan", serde_json::Value::Null),
                    Duration::from_secs(30),
                    json,
                    render_wifi_scan,
                )
                .await
            }
            WifiAction::Disconnect => {
                request_fmt(
                    Request::new("wifi.disconnect", serde_json::Value::Null),
                    DEFAULT_TIMEOUT,
                    json,
                    render_wifi_status,
                )
                .await
            }
            WifiAction::Autoconnect => {
                request_fmt(
                    Request::new("wifi.autoconnect", serde_json::Value::Null),
                    Duration::from_secs(120),
                    json,
                    render_wifi_status,
                )
                .await
            }
            WifiAction::Power { state } => {
                let label = match state {
                    PowerState::On => "on",
                    PowerState::Off => "off",
                };
                request_fmt(
                    Request::new(
                        "wifi.power",
                        serde_json::json!({ "enabled": matches!(state, PowerState::On) }),
                    ),
                    DEFAULT_TIMEOUT,
                    json,
                    move |_| format!("Wi-Fi radio {label}"),
                )
                .await
            }
            WifiAction::Known => {
                request_fmt(
                    Request::new("wifi.known", serde_json::Value::Null),
                    DEFAULT_TIMEOUT,
                    json,
                    render_known_networks,
                )
                .await
            }
            WifiAction::Forget { ssid, security } => {
                request_fmt(
                    Request::new("wifi.forget", forget_params(&ssid, security)),
                    DEFAULT_TIMEOUT,
                    json,
                    move |_| format!("Forgot {ssid}"),
                )
                .await
            }
            WifiAction::Connect {
                ssid,
                passphrase_stdin,
                wait,
            } => connect_wifi(ssid, passphrase_stdin, wait, json).await,
        },
        Commands::Vpn { action } => match action {
            VpnAction::Status => {
                request_fmt(
                    Request::new("vpn.status", serde_json::Value::Null),
                    DEFAULT_TIMEOUT,
                    json,
                    render_vpns,
                )
                .await
            }
            VpnAction::Up {
                profile,
                kind,
                auth_stdin,
            } => vpn_up(&profile, kind, auth_stdin, json).await,
            VpnAction::Down { profile, kind } => {
                request_fmt(
                    Request::new("vpn.down", vpn_params(&profile, kind)),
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
async fn vpn_up(profile: &str, kind: Option<VpnKindArg>, auth_stdin: bool, json: bool) -> u8 {
    let mut params = vpn_params(profile, kind);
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
    match send_request(request, Duration::from_secs(35)).await {
        Ok(response) => finish(response, json, render_vpns),
        Err(error) if needs_credentials(&error) => {
            // Auth profile: prompt and retry with credentials.
            match read_vpn_credentials() {
                Ok((username, password)) => {
                    let mut params = vpn_params(profile, kind);
                    params["username"] = serde_json::json!(username);
                    params["password"] = serde_json::json!(password);
                    let request = Request::new("vpn.up", params);
                    match send_request(request, Duration::from_secs(35)).await {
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

/// Prints one result and returns the process exit code.
fn finish(
    result: serde_json::Value,
    json: bool,
    render: impl FnOnce(&serde_json::Value) -> String,
) -> u8 {
    if json {
        println!(
            "{}",
            serde_json::to_string(&result).expect("serializable result")
        );
    } else {
        println!("{}", render(&result));
    }
    0
}

/// The line printed on stderr for an error: `Error: <message>`, or with
/// `--json` an object carrying the snake_case code and the message. A
/// daemon error keeps the daemon's own message.
fn error_line(json: bool, error: &ClientError) -> String {
    if json {
        serde_json::to_string(&serde_json::json!({
            "error": { "code": error.code(), "message": error.to_string() }
        }))
        .expect("serializable error")
    } else {
        format!("Error: {error}")
    }
}

/// The exit code for an error: `2` when the daemon is unreachable, `1`
/// for any other failure.
fn error_exit_code(error: &ClientError) -> u8 {
    match error.code() {
        ErrorCode::DaemonUnreachable => 2,
        _ => 1,
    }
}

/// Prints one transport/daemon error and returns the process exit code.
fn print_cli_error(json: bool, error: &ClientError) -> u8 {
    eprintln!("{}", error_line(json, error));
    error_exit_code(error)
}

/// Sends one request, prints the outcome (human or JSON), returns the code.
async fn request_fmt(
    request: Request,
    response_timeout: Duration,
    json: bool,
    render: impl FnOnce(&serde_json::Value) -> String + Send,
) -> u8 {
    match send_request(request, response_timeout).await {
        Ok(response) => finish(response, json, render),
        Err(error) => print_cli_error(json, &error),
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

async fn connect_wifi(ssid: String, passphrase_stdin: bool, wait: u64, json: bool) -> u8 {
    let request = Request::new("wifi.connect", serde_json::json!({ "ssid": ssid }));
    match send_request(request, Duration::from_secs(wait)).await {
        Ok(response) => finish(response, json, render_wifi_status),
        Err(error) if needs_credentials(&error) => {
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
            match send_request(request, Duration::from_secs(wait)).await {
                Ok(response) => finish(response, json, render_wifi_status),
                Err(error) => print_cli_error(json, &error),
            }
        }
        Err(error) => print_cli_error(json, &error),
    }
}

// ------------------------------------------------------------------ human renderers

fn render_daemon_status(result: &serde_json::Value) -> String {
    let status = result
        .get("status")
        .and_then(|value| value.as_str())
        .unwrap_or("unknown");
    let version = result
        .get("version")
        .and_then(|value| value.as_str())
        .unwrap_or("?");
    format!("nettray-daemon {version} ({status})")
}

fn render_state(result: &serde_json::Value) -> String {
    // `state.get` returns a StateSnapshot envelope {revision, state}.
    let Ok(snapshot) = serde_json::from_value::<nettray_core::state::StateSnapshot>(result.clone())
    else {
        return fallback_json(result);
    };
    let state = snapshot.state;

    let mut lines = vec![nettray_core::view::wifi_status_label(
        &state.wifi,
        state.wifi_powered,
    )];
    if let Some(url) = nettray_core::view::portal_url(&state) {
        lines.push(format!("Sign in at: {url}"));
    }

    if state.wired.interfaces.is_empty() {
        lines.push("Wired: no tracked interfaces".to_string());
    } else {
        for interface in &state.wired.interfaces {
            lines.push(format!(
                "Wired {}: {} ({})",
                interface.name,
                if interface.online {
                    "online"
                } else {
                    "offline"
                },
                interface.operational_state
            ));
        }
    }

    if state.vpns.is_empty() {
        lines.push("VPN: no profiles".to_string());
    } else {
        for vpn in &state.vpns {
            lines.push(vpn_line(&state.vpns, vpn));
        }
    }

    let airplane = matches!(
        state.airplane,
        nettray_core::types::AirplaneModeState::On { .. }
    );
    lines.push(format!(
        "Airplane mode: {}",
        if airplane { "on" } else { "off" }
    ));
    lines.join("\n")
}

fn render_wifi_status(result: &serde_json::Value) -> String {
    let Ok(status) = serde_json::from_value::<nettray_core::types::WifiStatus>(result.clone())
    else {
        return fallback_json(result);
    };
    match &status.state {
        nettray_core::types::WifiState::Connected {
            ssid,
            signal,
            portal,
        } => {
            let bars = nettray_core::view::signal_bars(*signal);
            let line = if bars.is_empty() {
                format!("Connected to {ssid} ({signal}%)")
            } else {
                format!("Connected to {ssid} {bars} ({signal}%)")
            };
            match portal {
                nettray_core::types::PortalState::Captive { url } => {
                    format!("{line}\nCaptive portal, sign in at: {url}")
                }
                nettray_core::types::PortalState::None => line,
            }
        }
        nettray_core::types::WifiState::Scanning => "Scanning…".to_string(),
        nettray_core::types::WifiState::Connecting => "Connecting…".to_string(),
        nettray_core::types::WifiState::Disconnected => "Not connected".to_string(),
    }
}

fn render_wifi_scan(result: &serde_json::Value) -> String {
    let Ok(status) = serde_json::from_value::<nettray_core::types::WifiStatus>(result.clone())
    else {
        return fallback_json(result);
    };

    let networks = nettray_core::view::sorted_networks(&status.networks);
    if networks.is_empty() {
        return "No networks found".to_string();
    }

    networks
        .iter()
        .map(|network| {
            let security = nettray_core::view::security_label(&network.security);
            let known = if network.known { ", known" } else { "" };
            format!(
                "{}  ({}{})  {}%",
                nettray_core::view::network_label(network),
                security,
                known,
                network.signal
            )
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// `name  (security[, hidden][, no autoconnect])  last connected <time>`,
/// one line per saved network, in iwd's terms.
fn render_known_networks(result: &serde_json::Value) -> String {
    let Ok(networks) =
        serde_json::from_value::<Vec<nettray_core::types::KnownWifiNetwork>>(result.clone())
    else {
        return fallback_json(result);
    };
    if networks.is_empty() {
        return "No saved networks".to_string();
    }
    nettray_core::view::sorted_known_networks(&networks)
        .iter()
        .map(|network| {
            let mut details = vec![nettray_core::view::known_security_label(network.security)];
            if network.hidden {
                details.push("hidden");
            }
            if !network.autoconnect {
                details.push("no autoconnect");
            }
            let last = match &network.last_connected {
                Some(time) => format!("last connected {time}"),
                None => "never connected".to_string(),
            };
            format!("{}  ({})  {last}", network.name, details.join(", "))
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn render_wired_state(result: &serde_json::Value) -> String {
    let Ok(wired) = serde_json::from_value::<nettray_core::types::WiredState>(result.clone())
    else {
        return fallback_json(result);
    };

    if wired.interfaces.is_empty() {
        return "No wired interfaces tracked".to_string();
    }
    wired
        .interfaces
        .iter()
        .map(|interface| {
            format!(
                "Wired {}: {} ({})",
                interface.name,
                if interface.online {
                    "online"
                } else {
                    "offline"
                },
                interface.operational_state
            )
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn render_vpns(result: &serde_json::Value) -> String {
    let Ok(vpns) = serde_json::from_value::<Vec<nettray_core::types::VpnState>>(result.clone())
    else {
        return fallback_json(result);
    };

    if vpns.is_empty() {
        return "No VPN profiles".to_string();
    }
    vpns.iter()
        .map(|vpn| vpn_line(&vpns, vpn))
        .collect::<Vec<_>>()
        .join("\n")
}

/// `VPN <name>: up|down`, with the kind in the name when it is shared.
fn vpn_line(vpns: &[nettray_core::types::VpnState], vpn: &nettray_core::types::VpnState) -> String {
    let state = if vpn.is_up() { "up" } else { "down" };
    format!("VPN {}: {state}", nettray_core::view::vpn_name(vpns, vpn))
}

fn render_airplane(result: &serde_json::Value) -> String {
    let Ok(airplane) =
        serde_json::from_value::<nettray_core::types::AirplaneModeState>(result.clone())
    else {
        return fallback_json(result);
    };
    format!(
        "Airplane mode: {}",
        match airplane {
            nettray_core::types::AirplaneModeState::On { .. } => "on",
            nettray_core::types::AirplaneModeState::Off => "off",
        }
    )
}

/// Renderers are total: if a payload does not match the expected shape, the
/// raw JSON is shown instead of failing the command.
fn fallback_json(result: &serde_json::Value) -> String {
    serde_json::to_string_pretty(result).unwrap_or_else(|_| result.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use nettray_core::view;

    fn parse(args: &[&str]) -> Result<Mode, clap::Error> {
        Cli::try_parse_from(std::iter::once("nettray").chain(args.iter().copied())).and_then(mode)
    }

    #[test]
    fn daemon_and_tray_flags_select_their_mode() {
        assert!(matches!(parse(&["--daemon"]), Ok(Mode::Daemon)));
        assert!(matches!(parse(&["--tray"]), Ok(Mode::Tray)));
        assert!(matches!(
            parse(&["--json", "state"]),
            Ok(Mode::Command {
                command: Commands::State,
                json: true
            })
        ));
    }

    #[test]
    fn daemon_and_tray_flags_take_nothing_else() {
        for args in [
            &["--daemon", "--tray"][..],
            &["--daemon", "--json"],
            &["--tray", "state"],
            &["--daemon", "daemon", "status"],
            &["state", "--daemon"],
            &["--tray", "--verbose"],
        ] {
            assert!(parse(args).is_err(), "{args:?} was accepted");
        }
    }

    #[test]
    fn a_command_line_without_a_subcommand_or_flag_is_rejected() {
        assert!(parse(&[]).is_err());
        assert!(parse(&["--json"]).is_err());
    }

    #[test]
    fn daemon_status_renders_a_human_line() {
        let result = serde_json::json!({ "status": "running", "version": "0.1.0" });
        assert_eq!(
            render_daemon_status(&result),
            "nettray-daemon 0.1.0 (running)"
        );
    }

    #[test]
    fn state_renders_a_multi_line_summary() {
        let state = nettray_core::types::NettrayState {
            wifi: nettray_core::types::WifiState::Connected {
                ssid: "home".to_string(),
                portal: nettray_core::types::PortalState::None,
                signal: 90,
            },
            wired: nettray_core::types::WiredState {
                interfaces: vec![nettray_core::types::WiredInterface {
                    index: 2,
                    name: "eth0".to_string(),
                    operational_state: "routable".to_string(),
                    carrier_state: "carrier".to_string(),
                    online_state: "online".to_string(),
                    administrative_state: "configured".to_string(),
                    online: true,
                }],
            },
            vpns: vec![nettray_core::types::VpnState::Up {
                profile: "office".to_string(),
                kind: nettray_core::types::VpnKind::WireGuard,
            }],
            ..Default::default()
        };
        let snapshot = nettray_core::state::StateSnapshot { revision: 7, state };
        let result = serde_json::to_value(&snapshot).expect("serialize snapshot");

        assert_eq!(
            render_state(&result),
            "Wi-Fi: connected to home ▂▄▆█ (90%)\nWired eth0: online (routable)\nVPN office: up\nAirplane mode: off"
        );
    }

    #[test]
    fn empty_state_sections_have_explicit_lines() {
        let snapshot = nettray_core::state::StateSnapshot {
            revision: 1,
            state: nettray_core::types::NettrayState::default(),
        };
        let result = serde_json::to_value(&snapshot).expect("serialize snapshot");
        assert_eq!(
            render_state(&result),
            "Wi-Fi: disconnected\nWired: no tracked interfaces\nVPN: no profiles\nAirplane mode: off"
        );
    }

    #[test]
    fn wifi_scan_renders_sorted_human_lines() {
        let status = nettray_core::types::WifiStatus {
            state: nettray_core::types::WifiState::Disconnected,
            networks: vec![home_network_json("weak", 20), home_network_json("best", 90)],
            powered: true,
        };
        let result = serde_json::to_value(&status).expect("serialize status");

        assert_eq!(
            render_wifi_scan(&result),
            "▂▄▆█ best  (psk)  90%\n▂ weak  (psk)  20%"
        );
    }

    #[test]
    fn empty_scan_says_so() {
        let status = nettray_core::types::WifiStatus {
            state: nettray_core::types::WifiState::Disconnected,
            networks: Vec::new(),
            powered: true,
        };
        let result = serde_json::to_value(&status).expect("serialize status");
        assert_eq!(render_wifi_scan(&result), "No networks found");
    }

    #[test]
    fn saved_networks_render_one_line_each() {
        let result = serde_json::json!([
            {"name": "work", "security": "8021x", "hidden": true, "autoconnect": false,
             "last_connected": null},
            {"name": "home", "security": "Psk", "hidden": false, "autoconnect": true,
             "last_connected": "2026-12-16T10:00:00Z"},
        ]);
        assert_eq!(
            render_known_networks(&result),
            "home  (psk)  last connected 2026-12-16T10:00:00Z\n\
             work  (8021x, hidden, no autoconnect)  never connected"
        );
        assert_eq!(
            render_known_networks(&serde_json::json!([])),
            "No saved networks"
        );
    }

    #[test]
    fn forget_sends_the_security_only_when_given() {
        assert_eq!(
            forget_params("guest", None),
            serde_json::json!({"ssid": "guest"})
        );
        assert_eq!(
            forget_params("guest", Some(SecurityArg::Wpa8021x)),
            serde_json::json!({"ssid": "guest", "security": "8021x"})
        );
        assert!(matches!(
            parse(&["wifi", "forget", "guest", "--security", "8021x"]),
            Ok(Mode::Command { .. })
        ));
        assert!(parse(&["wifi", "forget", "guest", "--security", "wep"]).is_err());
    }

    fn home_network_json(ssid: &str, signal: u8) -> nettray_core::types::WifiNetwork {
        nettray_core::types::WifiNetwork {
            path: format!("/net/connman/iwd/0/3/{ssid}"),
            ssid: ssid.to_string(),
            security: nettray_core::types::WifiSecurity::Psk,
            signal,
            known: false,
            connected: false,
        }
    }

    #[test]
    fn wifi_status_renders_the_connection_line() {
        let status = nettray_core::types::WifiStatus {
            state: nettray_core::types::WifiState::Connected {
                ssid: "home".to_string(),
                portal: nettray_core::types::PortalState::None,
                signal: 90,
            },
            networks: Vec::new(),
            powered: true,
        };
        let result = serde_json::to_value(&status).expect("serialize status");
        assert_eq!(render_wifi_status(&result), "Connected to home ▂▄▆█ (90%)");

        let disconnected = nettray_core::types::WifiStatus {
            state: nettray_core::types::WifiState::Disconnected,
            networks: Vec::new(),
            powered: true,
        };
        let result = serde_json::to_value(&disconnected).expect("serialize status");
        assert_eq!(render_wifi_status(&result), "Not connected");
    }

    #[test]
    fn a_captive_portal_prints_its_sign_in_page() {
        let wifi = nettray_core::types::WifiState::Connected {
            ssid: "cafe".to_string(),
            portal: nettray_core::types::PortalState::Captive {
                url: "http://portal.test/login".to_string(),
            },
            signal: 60,
        };
        let status = nettray_core::types::WifiStatus {
            state: wifi.clone(),
            networks: Vec::new(),
            powered: true,
        };
        let result = serde_json::to_value(&status).expect("serialize status");
        assert_eq!(
            render_wifi_status(&result),
            "Connected to cafe ▂▄▆ (60%)\nCaptive portal, sign in at: http://portal.test/login"
        );

        let snapshot = nettray_core::state::StateSnapshot {
            revision: 1,
            state: nettray_core::types::NettrayState {
                wifi,
                ..Default::default()
            },
        };
        let result = serde_json::to_value(&snapshot).expect("serialize snapshot");
        assert!(render_state(&result).starts_with(
            "Wi-Fi: connected to cafe ▂▄▆ (60%), sign-in required\n\
             Sign in at: http://portal.test/login\n"
        ));
    }

    #[test]
    fn vpns_render_one_line_per_profile() {
        let vpns = vec![
            nettray_core::types::VpnState::Down {
                profile: "corp".to_string(),
                kind: nettray_core::types::VpnKind::OpenVPN,
            },
            nettray_core::types::VpnState::Up {
                profile: "office".to_string(),
                kind: nettray_core::types::VpnKind::WireGuard,
            },
        ];
        let result = serde_json::to_value(&vpns).expect("serialize vpns");
        assert_eq!(render_vpns(&result), "VPN corp: down\nVPN office: up");
    }

    #[test]
    fn a_shared_vpn_name_renders_with_its_kind() {
        let vpns = vec![
            nettray_core::types::VpnState::Up {
                profile: "office".to_string(),
                kind: nettray_core::types::VpnKind::WireGuard,
            },
            nettray_core::types::VpnState::Down {
                profile: "office".to_string(),
                kind: nettray_core::types::VpnKind::OpenVPN,
            },
        ];
        let result = serde_json::to_value(&vpns).expect("serialize vpns");
        assert_eq!(
            render_vpns(&result),
            "VPN office (WireGuard): up\nVPN office (OpenVPN): down"
        );
    }

    #[test]
    fn vpn_params_carry_the_kind_only_when_given() {
        assert_eq!(
            vpn_params("office", None),
            serde_json::json!({"profile": "office"})
        );
        assert_eq!(
            vpn_params("office", Some(VpnKindArg::Openvpn)),
            serde_json::json!({"profile": "office", "kind": "OpenVPN"})
        );
    }

    #[test]
    fn airplane_renders_the_state() {
        let result = serde_json::to_value(nettray_core::types::AirplaneModeState::Off)
            .expect("serialize airplane");
        assert_eq!(render_airplane(&result), "Airplane mode: off");
    }

    #[test]
    fn unexpected_payloads_fall_back_to_raw_json() {
        let result = serde_json::json!({ "unexpected": true });
        assert!(render_state(&result).contains("\"unexpected\""));
    }

    fn daemon_error(code: ErrorCode, message: &str) -> ClientError {
        ClientError::Daemon(nettray_core::ipc::ErrorResponse {
            code,
            message: message.to_string(),
        })
    }

    #[test]
    fn a_daemon_error_prints_the_daemon_message() {
        let error = daemon_error(
            ErrorCode::InvalidParams,
            "office exists as WireGuard and OpenVPN; specify its kind",
        );

        assert_eq!(
            error_line(false, &error),
            "Error: office exists as WireGuard and OpenVPN; specify its kind"
        );
        assert_eq!(
            error_line(true, &error),
            r#"{"error":{"code":"invalid_params","message":"office exists as WireGuard and OpenVPN; specify its kind"}}"#
        );
        assert_eq!(error_exit_code(&error), 1);
    }

    #[test]
    fn an_unreachable_daemon_exits_2() {
        let error = ClientError::DaemonUnreachable;

        assert_eq!(
            error_line(true, &error),
            r#"{"error":{"code":"daemon_unreachable","message":"daemon unreachable"}}"#
        );
        assert_eq!(error_exit_code(&error), 2);
    }

    #[test]
    fn local_failures_are_internal_errors() {
        let error = ClientError::ConnectionClosed;

        assert!(error_line(true, &error).contains(r#""code":"internal_error""#));
        assert_eq!(error_exit_code(&error), 1);
    }

    #[test]
    fn only_credential_required_asks_for_credentials() {
        assert!(needs_credentials(&daemon_error(
            ErrorCode::CredentialRequired,
            "passphrase required"
        )));
        assert!(!needs_credentials(&daemon_error(
            ErrorCode::InvalidParams,
            "bad"
        )));
        assert!(!needs_credentials(&ClientError::Timeout));
    }

    #[test]
    fn levers_use_the_shared_helpers() {
        assert_eq!(view::lever_label("VPN office", true), "VPN office: On  ──●");
    }
}
