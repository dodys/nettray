// SPDX-License-Identifier: MIT
mod actions;
mod backends;
mod prefer_wired;
mod socket;
mod state;

use std::sync::Arc;

use nettray_core::Config;
use state::DaemonState;
use tokio::sync::Mutex;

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
    let mut daemon_state = DaemonState::new(&config).await?;
    daemon_state.refresh_state().await?;
    let daemon_state = Arc::new(Mutex::new(daemon_state));

    if let Err(error) = DaemonState::spawn_wired_monitor(&daemon_state).await {
        log::warn!("wired event monitoring unavailable: {error}");
    }

    if let Err(error) = DaemonState::spawn_wifi_monitor(&daemon_state).await {
        log::warn!("wifi event monitoring unavailable: {error}");
    }

    if let Err(error) = DaemonState::spawn_vpn_monitor(&daemon_state).await {
        log::warn!("vpn event monitoring unavailable: {error}");
    }

    log::info!("Nettray-daemon ready");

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
