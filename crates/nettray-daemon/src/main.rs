// SPDX-License-Identifier: MIT
mod actions;
mod backends;
mod socket;
mod state;

use std::sync::Arc;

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

    let listener = socket::get_listener()?;
    let mut daemon_state = DaemonState::new().await?;
    daemon_state.refresh_state().await?;
    let daemon_state = Arc::new(Mutex::new(daemon_state));

    if let Err(error) = DaemonState::spawn_wifi_monitor(&daemon_state).await {
        log::warn!("wifi event monitoring unavailable: {error}");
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
