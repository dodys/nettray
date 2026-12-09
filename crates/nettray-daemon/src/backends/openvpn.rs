// SPDX-License-Identifier: MIT
use std::collections::HashMap;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use nettray_core::types::{VpnKind, VpnState};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::UnixStream;
use tokio::sync::{Mutex, mpsc};

use super::vpn::{VpnBackend, VpnCredentials};

const MANAGEMENT_CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
const DOWN_GRACE: Duration = Duration::from_secs(5);
/// How long `up` waits for the management handshake before returning; the
/// state monitor settles slower tunnels asynchronously.
const HANDSHAKE_WAIT: Duration = Duration::from_secs(15);

/// One parsed line from the OpenVPN management interface.
#[derive(Debug, PartialEq, Eq)]
enum ManagementEvent {
    /// `>STATE:<unix-ts>,<token>[,<desc>...]` — `CONNECTED`, `EXITING`, ...
    State { token: String },
    /// `>PASSWORD:Need '<label>' username|password` — auth data requested.
    PasswordNeeded { label: String },
    /// Info banners, logs and anything else.
    Other,
}

fn parse_management_line(line: &str) -> ManagementEvent {
    if let Some(rest) = line.strip_prefix(">STATE:") {
        let token = rest
            .split(',')
            .nth(1)
            .unwrap_or_default()
            .trim()
            .to_string();
        ManagementEvent::State { token }
    } else if let Some(rest) = line.strip_prefix(">PASSWORD:Need ") {
        let label = rest.split('\'').nth(1).unwrap_or("Auth").to_string();
        ManagementEvent::PasswordNeeded { label }
    } else {
        ManagementEvent::Other
    }
}

fn username_command(label: &str, username: &str) -> String {
    format!("username {} {}", quote(label), quote(username))
}

fn password_command(label: &str, password: &str) -> String {
    format!("password {} {}", quote(label), quote(password))
}

/// Quotes a management-interface argument: inside double quotes openvpn
/// reads `\"` and `\\` as literal characters. Line breaks cannot be quoted
/// at all; `validate_credentials` rejects them before anything is sent.
fn quote(value: &str) -> String {
    let mut quoted = String::with_capacity(value.len() + 2);
    quoted.push('"');
    for character in value.chars() {
        if matches!(character, '"' | '\\') {
            quoted.push('\\');
        }
        quoted.push(character);
    }
    quoted.push('"');
    quoted
}

/// Rejects credentials that cannot travel over the management socket: a
/// line break would end the command early and start another one.
fn validate_credentials(credentials: &VpnCredentials) -> io::Result<()> {
    let invalid = |value: &str| value.contains(['\n', '\r', '\0']);
    if invalid(&credentials.username) || invalid(&credentials.password) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "credentials must not contain line breaks or NUL characters",
        ));
    }
    Ok(())
}

/// Recognizes a state-response line from the `state` command: the format is
/// `<unix-ts>,<token>[,…]` — no `>STATE:` prefix, terminated by an `END`
/// line. Returns the state token.
fn state_response_token(line: &str) -> Option<String> {
    let mut fields = line.split(',');
    fields.next()?.trim().parse::<u64>().ok()?;
    fields.next()?.trim().to_string().into()
}

/// Scans the profile for a non-commented `auth-user-pass` directive.
/// Scans /proc for a running openvpn process started with `config_path`.
///
/// `cmdline` is NUL-separated; the first argument must be the openvpn
/// binary and one of the arguments must be the profile's config path.
fn find_running_pid(config_path: &Path) -> io::Result<Option<u32>> {
    for entry in std::fs::read_dir("/proc")? {
        let entry = entry?;
        let Ok(name) = entry.file_name().into_string() else {
            continue;
        };
        let Ok(pid) = name.parse::<u32>() else {
            continue;
        };

        let Ok(cmdline) = std::fs::read_to_string(entry.path().join("cmdline")) else {
            continue;
        };
        let mut arguments = cmdline.split('\0').filter(|argument| !argument.is_empty());
        let is_openvpn = arguments
            .next()
            .is_some_and(|binary| binary.ends_with("openvpn"));
        let has_config = arguments.any(|argument| argument == config_path.as_os_str());

        if is_openvpn && has_config {
            return Ok(Some(pid));
        }
    }
    Ok(None)
}

fn profile_requires_auth(path: &Path) -> io::Result<bool> {
    let content = std::fs::read_to_string(path)?;
    Ok(content.lines().any(|line| {
        let line = line.trim();
        !line.starts_with('#') && !line.starts_with(';') && line.starts_with("auth-user-pass")
    }))
}

enum ManagementCommand {
    /// Ask the OpenVPN process to shut down.
    Signal,
    /// Hard-kill the child process.
    Kill,
}

/// Live state of one spawned OpenVPN process.
struct Instance {
    /// Set once the management interface reports `CONNECTED`.
    connected: Arc<Mutex<bool>>,
    commands: mpsc::UnboundedSender<ManagementCommand>,
}

#[derive(Clone)]
pub struct OpenvpnBackend {
    config_dir: String,
    runtime_dir: PathBuf,
    instances: Arc<Mutex<HashMap<String, Arc<Instance>>>>,
    /// The daemon's refresh-event channel, handed over by
    /// `spawn_state_monitor`; the per-process watchers push to it whenever
    /// their tunnel state flips.
    events: Arc<tokio::sync::Mutex<Option<mpsc::UnboundedSender<()>>>>,
}

impl OpenvpnBackend {
    pub fn new(config_dir: impl Into<String>) -> Self {
        Self {
            config_dir: config_dir.into(),
            runtime_dir: PathBuf::from("/run/nettray/openvpn"),
            instances: Arc::new(Mutex::new(HashMap::new())),
            events: Arc::new(tokio::sync::Mutex::new(None)),
        }
    }

    fn config_path(&self, profile: &str) -> Option<PathBuf> {
        for extension in ["conf", "ovpn"] {
            let path = Path::new(&self.config_dir).join(format!("{profile}.{extension}"));
            if path.is_file() {
                return Some(path);
            }
        }
        None
    }

    fn management_socket_path(&self, profile: &str) -> PathBuf {
        self.runtime_dir.join(format!(
            "{}.sock",
            nettray_core::ifname::interface_name(profile, "nettray-ovpn")
        ))
    }

    fn state_for(&self, connected: bool, profile: &str) -> VpnState {
        if connected {
            VpnState::Up {
                profile: profile.to_string(),
                kind: VpnKind::OpenVPN,
            }
        } else {
            VpnState::Down {
                profile: profile.to_string(),
                kind: VpnKind::OpenVPN,
            }
        }
    }
}

#[async_trait]
impl VpnBackend for OpenvpnBackend {
    fn kind(&self) -> VpnKind {
        VpnKind::OpenVPN
    }

    async fn profiles(&self) -> io::Result<Vec<String>> {
        match std::fs::read_dir(&self.config_dir) {
            Ok(entries) => {
                let mut profiles = Vec::new();
                for entry in entries {
                    let path = entry?.path();
                    // OpenVPN profiles use .ovpn; accept .conf too (and
                    // prefer it when both exist — the dedupe below keeps
                    // the first).
                    let is_profile = path
                        .extension()
                        .is_some_and(|extension| extension == "conf" || extension == "ovpn");
                    if is_profile
                        && let Some(stem) = path.file_stem().and_then(|stem| stem.to_str())
                    {
                        profiles.push(stem.to_string());
                    }
                }
                profiles.sort();
                profiles.dedup();
                Ok(profiles)
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(Vec::new()),
            Err(error) => Err(error),
        }
    }

    async fn status(&self) -> io::Result<Vec<VpnState>> {
        let mut states = Vec::new();
        for profile in self.profiles().await? {
            let connected = match self.instances.lock().await.get(&profile) {
                Some(instance) => *instance.connected.lock().await,
                None => false,
            };
            states.push(self.state_for(connected, &profile));
        }
        Ok(states)
    }

    async fn up(
        &self,
        profile: &str,
        credentials: Option<&VpnCredentials>,
    ) -> io::Result<VpnState> {
        let Some(config_path) = self.config_path(profile) else {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                format!("unknown OpenVPN profile: {profile}"),
            ));
        };
        if let Some(credentials) = credentials {
            validate_credentials(credentials)?;
        }

        let mut instances = self.instances.lock().await;
        if let Some(existing) = instances.get(profile) {
            let connected = *existing.connected.lock().await;
            if connected {
                // Idempotent: the tunnel is genuinely up — no credentials
                // needed to confirm what is already running.
                return Ok(self.state_for(true, profile));
            }
            // A spawned-but-never-connected instance must not wedge future
            // attempts: kill it and respawn fresh below.
            log::info!("openvpn {profile}: replacing a stale instance");
            let _ = existing.commands.send(ManagementCommand::Kill);
            instances.remove(profile);
        }

        // Mirror the Wi-Fi pattern: an auth profile without credentials
        // answers `credential_required` instead of spawning a process that
        // stalls waiting for a management handshake nobody will answer.
        if profile_requires_auth(&config_path)? && credentials.is_none() {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                format!("openvpn profile {profile} requires authentication"),
            ));
        }

        let socket_path = self.management_socket_path(profile);
        if let Some(dir) = socket_path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let _ = std::fs::remove_file(&socket_path);

        // openvpn's log output goes to stdout — capture both streams into a
        // per-profile file so its diagnostics are actually readable.
        let log_path = socket_path.with_extension("log");
        let log_file = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&log_path)?;

        let child = tokio::process::Command::new("openvpn")
            .arg("--config")
            .arg(&config_path)
            // Profiles may reference files (ca, cert, auth-user-pass, …)
            // relative to themselves; openvpn resolves those against the
            // process CWD, so anchor it at the config directory.
            .arg("--cd")
            .arg(Path::new(&self.config_dir))
            // `--management` needs the socket type: without "unix" it
            // treats the path as a TCP host:port and never listens.
            .arg("--management")
            .arg(&socket_path)
            .arg("unix")
            .arg("--management-query-passwords")
            // The profile's own verbosity must not silence the management
            // protocol or the diagnostics; the last value wins.
            .arg("--verb")
            .arg("4")
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::from(log_file.try_clone()?))
            .stderr(std::process::Stdio::from(log_file))
            .spawn()
            .map_err(|error| io::Error::other(format!("spawn openvpn: {error}")))?;

        let (commands_tx, commands_rx) = mpsc::unbounded_channel();
        let instance = Arc::new(Instance {
            connected: Arc::new(Mutex::new(false)),
            commands: commands_tx,
        });
        instances.insert(profile.to_string(), Arc::clone(&instance));
        drop(instances);

        // The watcher owns the child: it connects to the management socket,
        // drives the protocol, reaps the process on exit and cleans up.
        let watcher = OpenvpnWatcher {
            profile: profile.to_string(),
            socket_path,
            credentials: credentials.map(|credentials| Arc::new(Mutex::new(credentials.clone()))),
            child: Mutex::new(Some(child)),
            pid: None,
            commands: commands_rx,
            instances: Arc::clone(&self.instances),
            connected: Arc::clone(&instance.connected),
            events: Arc::clone(&self.events),
            last_state: Mutex::new(None),
        };
        tokio::spawn(watcher.run());

        // Give the management handshake a moment so the returned state is
        // meaningful ("up" = actually connected); slow tunnels still settle
        // asynchronously via the state monitor. If the process dies during
        // the wait, report immediately instead of hanging the full window.
        let deadline = tokio::time::Instant::now() + HANDSHAKE_WAIT;
        let mut vanished = false;
        loop {
            let snapshot = {
                let instances = self.instances.lock().await;
                match instances.get(profile) {
                    Some(instance) => Some(*instance.connected.lock().await),
                    None => None,
                }
            };
            match snapshot {
                None => {
                    vanished = true;
                    break;
                }
                Some(true) => break,
                Some(false) => {}
            }
            if tokio::time::Instant::now() >= deadline {
                break;
            }
            tokio::time::sleep(Duration::from_millis(200)).await;
        }

        let connected = if vanished {
            false
        } else {
            let instances = self.instances.lock().await;
            match instances.get(profile) {
                Some(instance) => *instance.connected.lock().await,
                None => false,
            }
        };
        Ok(self.state_for(connected, profile))
    }

    async fn down(&self, profile: &str) -> io::Result<VpnState> {
        let instance = self.instances.lock().await.get(profile).cloned();
        let Some(instance) = instance else {
            // Not running: idempotent.
            return Ok(VpnState::Down {
                profile: profile.to_string(),
                kind: VpnKind::OpenVPN,
            });
        };

        let _ = instance.commands.send(ManagementCommand::Signal);
        let deadline = tokio::time::Instant::now() + DOWN_GRACE;
        while tokio::time::Instant::now() < deadline {
            if self.instances.lock().await.get(profile).is_none() {
                return Ok(VpnState::Down {
                    profile: profile.to_string(),
                    kind: VpnKind::OpenVPN,
                });
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }

        // SIGTERM was not enough (or the management socket is gone).
        let _ = instance.commands.send(ManagementCommand::Kill);
        self.instances.lock().await.remove(profile);
        Ok(VpnState::Down {
            profile: profile.to_string(),
            kind: VpnKind::OpenVPN,
        })
    }

    async fn spawn_state_monitor(&self, events: mpsc::UnboundedSender<()>) -> io::Result<()> {
        *self.events.lock().await = Some(events);
        Ok(())
    }

    /// Re-adopts tunnels that are still running from a previous daemon
    /// lifetime: scans /proc for openvpn processes started from this
    /// backend's profiles and attaches a watcher to each, without
    /// respawning. The still-live management socket carries the state.
    async fn adopt_orphans(&self) -> io::Result<()> {
        for profile in self.profiles().await? {
            let Some(config_path) = self.config_path(&profile) else {
                continue;
            };
            if self.instances.lock().await.contains_key(&profile) {
                continue;
            }
            let Some(pid) = find_running_pid(&config_path)? else {
                continue;
            };
            log::info!("openvpn {profile}: adopting running process (pid {pid})");

            let socket_path = self.management_socket_path(&profile);
            let (commands_tx, commands_rx) = mpsc::unbounded_channel();
            // Optimistic: the process is alive, so the tunnel is treated as
            // up; the first state poll (within a second) corrects it.
            let instance = Arc::new(Instance {
                connected: Arc::new(Mutex::new(true)),
                commands: commands_tx,
            });
            self.instances
                .lock()
                .await
                .insert(profile.clone(), Arc::clone(&instance));

            let watcher = OpenvpnWatcher {
                profile: profile.clone(),
                socket_path,
                credentials: None,
                child: Mutex::new(None),
                pid: Some(pid),
                commands: commands_rx,
                instances: Arc::clone(&self.instances),
                connected: Arc::clone(&instance.connected),
                events: Arc::clone(&self.events),
                last_state: Mutex::new(Some("CONNECTED".to_string())),
            };
            tokio::spawn(watcher.run());
        }
        Ok(())
    }
}

/// Owns one OpenVPN child process and its management connection.
struct OpenvpnWatcher {
    profile: String,
    socket_path: PathBuf,
    credentials: Option<Arc<Mutex<VpnCredentials>>>,
    child: Mutex<Option<tokio::process::Child>>,
    pid: Option<u32>,
    commands: mpsc::UnboundedReceiver<ManagementCommand>,
    instances: Arc<Mutex<HashMap<String, Arc<Instance>>>>,
    connected: Arc<Mutex<bool>>,
    events: Arc<tokio::sync::Mutex<Option<mpsc::UnboundedSender<()>>>>,
    last_state: Mutex<Option<String>>,
}

impl OpenvpnWatcher {
    async fn run(self) {
        let stream = match self.connect().await {
            Ok(stream) => stream,
            Err(error) => {
                log::warn!(
                    "openvpn {}: management connection failed: {error}",
                    self.profile
                );
                self.shutdown().await;
                return;
            }
        };
        self.drive_protocol(stream).await;
    }

    /// Reaps the child process (killing it if it lingers) and removes the
    /// instance from the map, so a failed attempt can never wedge future
    /// ones. Adopted processes are not ours to kill: the management
    /// connection closing is all the cleanup they need.
    async fn shutdown(self) {
        {
            let mut child = self.child.lock().await;
            if let Some(child) = child.as_mut() {
                match child.try_wait() {
                    Ok(Some(_)) => {}
                    _ => {
                        let _ = child.kill().await;
                        let _ = child.wait().await;
                    }
                }
            }
        }
        self.instances.lock().await.remove(&self.profile);
        *self.connected.lock().await = false;
    }

    async fn connect(&self) -> io::Result<UnixStream> {
        let deadline = tokio::time::Instant::now() + MANAGEMENT_CONNECT_TIMEOUT;
        loop {
            if tokio::time::Instant::now() >= deadline {
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "timed out connecting to the openvpn management socket",
                ));
            }
            match UnixStream::connect(&self.socket_path).await {
                Ok(stream) => return Ok(stream),
                Err(_) => tokio::time::sleep(Duration::from_millis(100)).await,
            }
        }
    }

    async fn drive_protocol(mut self, stream: UnixStream) {
        let (reader, mut writer) = stream.into_split();
        let mut lines = BufReader::new(reader).lines();

        // Management v6+ does not reliably push state notifications after the
        // credential exchange, so poll: `state` answers with the current
        // >STATE line, which our line handler processes like any other.
        let mut state_poll = tokio::time::interval(Duration::from_millis(1000));
        state_poll.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);

        loop {
            tokio::select! {
                line = lines.next_line() => {
                    match line {
                        Ok(Some(line)) => self.handle_line(&line, &mut writer).await,
                        Ok(None) => {
                            log::warn!("openvpn {}: management stream ended", self.profile);
                            break;
                        }
                        Err(error) => {
                            log::warn!("openvpn {}: management read failed: {error}", self.profile);
                            break;
                        }
                    }
                }
                command = self.commands.recv() => {
                    match command {
                        Some(ManagementCommand::Signal) => {
                            let _ = writer.write_all(b"signal SIGTERM\n").await;
                        }
                        Some(ManagementCommand::Kill) => {
                            let mut child = self.child.lock().await;
                            if let Some(child) = child.as_mut() {
                                let _ = child.kill().await;
                            } else if let Some(pid) = self.pid {
                                log::warn!(
                                    "openvpn {}: adopted process (pid {pid}) ignored SIGTERM; kill it manually",
                                    self.profile
                                );
                            } else {
                                log::warn!(
                                    "openvpn {}: process ignored SIGTERM; kill it manually",
                                    self.profile
                                );
                            }
                        }
                        None => break,
                    }
                }
                _ = state_poll.tick() => {
                    if writer.write_all(b"state\n").await.is_err() {
                        log::warn!("openvpn {}: management write failed", self.profile);
                        break;
                    }
                }
            }
        }

        log::warn!("openvpn {}: leaving the management loop", self.profile);
        self.shutdown().await;
    }

    async fn handle_line(&self, line: &str, writer: &mut tokio::net::unix::OwnedWriteHalf) {
        // The `state` command's response is "<unix-ts>,<token>[,…]" with an
        // "END" terminator; process it quietly — it arrives every poll.
        if line == "END" {
            return;
        }
        if let Some(token) = state_response_token(line) {
            self.process_state(&token).await;
            return;
        }

        log::debug!("openvpn {}: mgmt: {line}", self.profile);
        match parse_management_line(line) {
            ManagementEvent::State { token } => self.process_state(&token).await,
            ManagementEvent::PasswordNeeded { label } => {
                self.answer_credentials(&label, writer).await;
            }
            ManagementEvent::Other => {}
        }
    }

    /// Applies a state token, logging and notifying only when it changes.
    async fn process_state(&self, token: &str) {
        let mut last_state = self.last_state.lock().await;
        if last_state.as_deref() == Some(token) {
            return;
        }
        *last_state = Some(token.to_string());
        drop(last_state);

        let connected = token == "CONNECTED";
        log::info!("openvpn {}: state {token}", self.profile);
        let mut flag = self.connected.lock().await;
        if *flag != connected {
            *flag = connected;
            // State changed on its own: tell the daemon to refresh.
            if let Some(events) = self.events.lock().await.clone() {
                let _ = events.send(());
            }
        }
        // `up` returns Down until the tunnel is actually connected;
        // clients learn about the change through state events.
    }

    /// Answers an auth request with both credentials.
    ///
    /// Modern openvpn asks once (`>PASSWORD:Need 'Auth' username/password`);
    /// older versions ask separately. Sending both commands covers either
    /// style — openvpn consumes them in order.
    async fn answer_credentials(&self, label: &str, writer: &mut tokio::net::unix::OwnedWriteHalf) {
        let Some(credentials) = &self.credentials else {
            log::warn!(
                "openvpn {}: auth requested but no credentials were provided",
                self.profile
            );
            return;
        };
        let credentials = credentials.lock().await;
        log::debug!("openvpn {}: answering auth request", self.profile);
        for command in [
            username_command(label, &credentials.username),
            password_command(label, &credentials.password),
        ] {
            let _ = writer.write_all(command.as_bytes()).await;
            let _ = writer.write_all(b"\n").await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn state_responses_are_recognized_without_the_gt_prefix() {
        assert_eq!(
            state_response_token("1796451098,CONNECTED,SUCCESS,10.8.0.6,81.243.160.2,1194,,"),
            Some("CONNECTED".to_string())
        );
        assert_eq!(
            state_response_token("1796451097,CONNECTING,,,,,,"),
            Some("CONNECTING".to_string())
        );
        // Non-state lines must not be mistaken for state responses.
        assert_eq!(
            state_response_token("SUCCESS: 'Auth' username entered"),
            None
        );
        assert_eq!(state_response_token(">STATE:1,CONNECTED"), None);
        assert_eq!(state_response_token("END"), None);
    }

    #[test]
    fn auth_profiles_are_detected_from_their_directives() {
        let dir = std::env::temp_dir().join(format!("nettray-auth-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("create temp dir");

        let auth = dir.join("auth.conf");
        std::fs::write(
            &auth,
            b"client\nauth-user-pass\nremote vpn.example.com 1194\n",
        )
        .expect("write profile");
        assert!(profile_requires_auth(&auth).expect("readable"));

        let commented = dir.join("commented.conf");
        std::fs::write(
            &commented,
            b"client\n# auth-user-pass with credentials\nremote vpn.example.com 1194\n",
        )
        .expect("write profile");
        assert!(
            !profile_requires_auth(&commented).expect("readable"),
            "commented-out directives do not require auth"
        );

        let plain = dir.join("plain.conf");
        std::fs::write(&plain, b"client\nremote vpn.example.com 1194\n").expect("write profile");
        assert!(!profile_requires_auth(&plain).expect("readable"));

        std::fs::remove_dir_all(&dir).expect("cleanup");
    }

    #[test]
    fn profiles_accept_ovpn_and_conf() {
        let dir = std::env::temp_dir().join(format!("nettray-ovpn-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("create temp dir");
        std::fs::write(dir.join("VPNConfig.ovpn"), b"client\n").expect("write ovpn");
        std::fs::write(dir.join("office.conf"), b"client\n").expect("write conf");

        let backend = OpenvpnBackend::new(dir.to_str().unwrap());
        let profiles = tokio::runtime::Runtime::new()
            .unwrap()
            .block_on(backend.profiles())
            .expect("list profiles");
        assert_eq!(profiles, ["VPNConfig", "office"]);

        // The resolver prefers .conf, then falls back to .ovpn.
        assert_eq!(backend.config_path("office"), Some(dir.join("office.conf")));
        assert_eq!(
            backend.config_path("VPNConfig"),
            Some(dir.join("VPNConfig.ovpn"))
        );
        assert_eq!(backend.config_path("missing"), None);

        std::fs::remove_dir_all(&dir).expect("cleanup");
    }

    #[test]
    fn state_lines_are_parsed() {
        assert_eq!(
            parse_management_line(">STATE:1700000000,CONNECTED,SUCCESS,"),
            ManagementEvent::State {
                token: "CONNECTED".to_string()
            }
        );
        assert_eq!(
            parse_management_line(">STATE:1700000001,EXITING,SUCCESS"),
            ManagementEvent::State {
                token: "EXITING".to_string()
            }
        );
        assert_eq!(
            parse_management_line(">STATE:1700000002,RECONNECTING,ping-restart"),
            ManagementEvent::State {
                token: "RECONNECTING".to_string()
            }
        );
    }

    #[test]
    fn auth_requests_are_parsed_with_their_label() {
        assert_eq!(
            parse_management_line(">PASSWORD:Need 'Auth' username"),
            ManagementEvent::PasswordNeeded {
                label: "Auth".to_string()
            }
        );
        assert_eq!(
            parse_management_line(">PASSWORD:Need 'Auth' password"),
            ManagementEvent::PasswordNeeded {
                label: "Auth".to_string()
            }
        );
    }

    #[test]
    fn info_and_log_lines_are_ignored() {
        assert_eq!(
            parse_management_line(">INFO:OpenVPN Management Interface Version 1"),
            ManagementEvent::Other
        );
        assert_eq!(
            parse_management_line("SUCCESS: pid=123"),
            ManagementEvent::Other
        );
        assert_eq!(parse_management_line(""), ManagementEvent::Other);
    }

    #[test]
    fn credential_commands_are_quoted() {
        assert_eq!(
            username_command("Auth", "user"),
            "username \"Auth\" \"user\""
        );
        assert_eq!(
            password_command("Auth", "secret"),
            "password \"Auth\" \"secret\""
        );
    }

    #[test]
    fn quotes_and_backslashes_in_credentials_are_escaped() {
        assert_eq!(
            password_command("Auth", r#"pa"ss\word"#),
            r#"password "Auth" "pa\"ss\\word""#
        );
    }

    #[test]
    fn credentials_with_line_breaks_are_rejected() {
        for password in ["one\nsignal SIGTERM", "cr\r", "nul\0"] {
            let credentials = VpnCredentials {
                username: "user".to_string(),
                password: password.to_string(),
            };
            let error = validate_credentials(&credentials).expect_err("must be rejected");
            assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
        }
        let plain = VpnCredentials {
            username: "user".to_string(),
            password: r#"any "printable" \ text"#.to_string(),
        };
        assert!(validate_credentials(&plain).is_ok());
    }
}
