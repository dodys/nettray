// SPDX-License-Identifier: MIT
mod actions;
mod backends;
mod prefer_wired;
mod socket;
mod state;

#[cfg(test)]
mod integration_tests;

use std::sync::Arc;

use nettray_core::Config;
use state::DaemonState;

#[derive(thiserror::Error, Debug)]
enum DaemonError {
    #[error("IO error: {0}")]
    Io(#[from] std::io::Error),
    #[error("JSON error: {0}")]
    Json(#[from] serde_json::Error),
}

#[tokio::main]
async fn main() -> Result<(), DaemonError> {
    env_logger::init();

    let config = load_config()?;
    log::info!(
        "prefer_wired configured as enabled={}",
        config.prefer_wired.enabled
    );

    let listener = socket::get_listener()?;
    let daemon_state = Arc::new(DaemonState::new(&config).await?);
    daemon_state.refresh_state().await;

    if let Err(error) = DaemonState::spawn_wired_monitor(&daemon_state).await {
        log::warn!("wired event monitoring unavailable: {error}");
    }

    if let Err(error) = DaemonState::spawn_wifi_monitor(&daemon_state).await {
        log::warn!("wifi event monitoring unavailable: {error}");
    }

    if let Err(error) = DaemonState::spawn_vpn_monitor(&daemon_state).await {
        log::warn!("vpn event monitoring unavailable: {error}");
    }

    if let Err(error) =
        DaemonState::spawn_portal_monitor(&daemon_state, state::PortalTiming::default()).await
    {
        log::warn!("captive portal detection unavailable: {error}");
    }

    log::info!("Nettray-daemon ready");
    sd_notify_ready();

    loop {
        let (socket, _) = listener.accept().await?;
        let state = Arc::clone(&daemon_state);

        tokio::spawn(async move {
            if let Err(error) = socket::serve_connection(socket, state).await {
                log::debug!("client connection ended: {error}");
            }
        });
    }
}

/// Best-effort systemd readiness notification for `Type=notify`.
///
/// Sends `READY=1` over the socket systemd provides in `NOTIFY_SOCKET`
/// (which may be an abstract socket, marked with a leading `@`). Without
/// systemd the variable is unset and this is a no-op.
fn sd_notify_ready() {
    let Ok(notify_socket) = std::env::var("NOTIFY_SOCKET") else {
        return;
    };

    const READY: &[u8] = b"READY=1";
    let datagram = match std::os::unix::net::UnixDatagram::unbound() {
        Ok(datagram) => datagram,
        Err(error) => {
            log::debug!("sd_notify: could not create datagram socket: {error}");
            return;
        }
    };

    if let Some(abstract_name) = notify_socket.strip_prefix('@') {
        #[cfg(target_os = "linux")]
        {
            use std::os::linux::net::SocketAddrExt;
            use std::os::unix::net::SocketAddr;

            match SocketAddr::from_abstract_name(abstract_name) {
                Ok(address) => {
                    if let Err(error) = datagram.send_to_addr(READY, &address) {
                        log::debug!("sd_notify: send failed: {error}");
                    }
                }
                Err(error) => log::debug!("sd_notify: bad abstract name: {error}"),
            }
        }
    } else if let Err(error) = datagram.send_to(READY, &notify_socket) {
        log::debug!("sd_notify: send failed: {error}");
    }
}

fn load_config() -> Result<Config, DaemonError> {
    let path =
        std::env::var("NETTRAY_CONFIG").unwrap_or_else(|_| "/etc/nettray/config.toml".to_string());

    match Config::load(&path) {
        Ok(config) => Ok(config),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            log::info!("configuration file {path} not found; using defaults");
            Ok(Config::default())
        }
        Err(error) => Err(error.into()),
    }
}
