// SPDX-License-Identifier: MIT
mod icons;
mod passphrase;
mod portal;
mod tray;
mod view;

use std::process::ExitCode;
use std::time::Duration;

use ksni::Handle;
use ksni::TrayMethods;
use nettray_core::client::{Client, ClientError};
use nettray_core::ipc::{ErrorCode, Request};
use nettray_core::state::StateSnapshot;
use nettray_core::types::VpnKind;
use serde_json::Value;
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};
use tokio::sync::oneshot;
use tokio::sync::watch;

use crate::tray::{Action, TrayState};

const DEFAULT_TIMEOUT: Duration = Duration::from_secs(5);
const SCAN_TIMEOUT: Duration = Duration::from_secs(60);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(60);
/// vpn.up waits for the openvpn management handshake (up to 15s); vpn.down
/// grants SIGTERM a 5s grace. One generous timeout covers both.
const VPN_TIMEOUT: Duration = Duration::from_secs(20);
const STARTUP_STATE_TIMEOUT: Duration = Duration::from_secs(3);
const INITIAL_RECONNECT_DELAY: Duration = Duration::from_secs(1);
const MAX_RECONNECT_DELAY: Duration = Duration::from_secs(10);

#[tokio::main]
async fn main() -> ExitCode {
    env_logger::init();

    icons::install_icon_theme();
    if let Some(path) = icons::icon_theme_path() {
        log::debug!("embedded icon theme installed at {path}");
    }

    let client = Client::from_env();

    // Fetch the state before registering the tray so the first icon and
    // menu the SNI host sees are already accurate.
    let initial = initial_state(&client).await;
    if initial.is_none() {
        log::warn!("daemon unreachable at startup; starting offline");
    }

    let (actions_tx, actions_rx) = unbounded_channel();
    let (quit_tx, quit_rx) = oneshot::channel();

    let tray = TrayState {
        snapshot: initial.clone(),
        daemon_connected: initial.is_some(),
        actions: actions_tx,
    };
    // At login the tray often starts before the bar that hosts it. Do not
    // fail when the tray host is missing; wait for it instead.
    let handle = match tray.assume_sni_available(true).spawn().await {
        Ok(handle) => handle,
        Err(error) => {
            log::error!("failed to start the system tray: {error}");
            return ExitCode::FAILURE;
        }
    };

    // The subscription task reads framed state events and forwards snapshots
    // to the updater task, which owns all tray mutations.
    let (snapshots_tx, snapshots_rx) = unbounded_channel();
    let updater = tokio::spawn(state_updater(handle.clone(), snapshots_rx));
    let worker = tokio::spawn(action_worker(client.clone(), actions_rx, quit_tx));
    let subscription = tokio::spawn(subscription_loop(
        client,
        handle.clone(),
        snapshots_tx.clone(),
    ));

    tokio::select! {
        _ = quit_rx => {}
        _ = subscription => {
            // The subscription loop never returns normally; reaching this
            // arm means it panicked or was dropped.
        }
    }

    updater.abort();
    worker.abort();

    ExitCode::SUCCESS
}

/// Fetches the current snapshot with a short timeout; `None` when the
/// daemon is unreachable so the tray can still start offline.
async fn initial_state(client: &Client) -> Option<StateSnapshot> {
    let result = client
        .request(
            Request::new("state.get", Value::Null),
            STARTUP_STATE_TIMEOUT,
        )
        .await
        .ok()?;
    serde_json::from_value(result).ok()
}

/// Keeps the tray connected to the daemon, reconnecting with backoff.
async fn subscription_loop(
    client: Client,
    handle: Handle<TrayState>,
    snapshots_tx: UnboundedSender<StateSnapshot>,
) {
    let (connected_tx, mut connected_rx) = watch::channel(false);
    let mut delay = INITIAL_RECONNECT_DELAY;

    loop {
        let mut on_snapshot = |snapshot: StateSnapshot| {
            let _ = connected_tx.send(true);
            let _ = snapshots_tx.send(snapshot);
        };

        match client.subscribe(&mut on_snapshot).await {
            Ok(()) => log::info!("daemon closed the subscription connection"),
            Err(error) => log::warn!("daemon connection failed: {error}"),
        }

        let _ = connected_tx.send(false);
        let _ = handle
            .update(|tray: &mut TrayState| tray.daemon_connected = false)
            .await;

        tokio::time::sleep(delay).await;
        if *connected_rx.borrow_and_update() {
            // The previous connection was live for a while; reset the backoff.
            delay = INITIAL_RECONNECT_DELAY;
        } else {
            delay = (delay * 2).min(MAX_RECONNECT_DELAY);
        }
    }
}

/// Applies forwarded snapshots to the tray.
async fn state_updater(
    handle: Handle<TrayState>,
    mut snapshots_rx: UnboundedReceiver<StateSnapshot>,
) {
    while let Some(snapshot) = snapshots_rx.recv().await {
        log::debug!(
            "state update revision={} icon={}",
            snapshot.revision,
            view::icon_name(&snapshot.state, true)
        );
        let _ = handle
            .update(|tray: &mut TrayState| {
                tray.snapshot = Some(snapshot.clone());
                tray.daemon_connected = true;
            })
            .await;
    }
}

/// Toggles a VPN profile, prompting for credentials when the daemon
/// reports the profile requires authentication.
async fn vpn_toggle(client: &Client, profile: &str, kind: VpnKind, up: bool) {
    let method = if up { "vpn.up" } else { "vpn.down" };
    log::info!("tray action: {method} profile={profile} kind={kind:?}");

    let request = Request::new(
        method,
        serde_json::json!({ "profile": profile, "kind": kind }),
    );
    let result = match client.request(request, VPN_TIMEOUT).await {
        Ok(result) => Ok(result),
        Err(error) if up && needs_credentials(&error) => {
            // Auth profile: ask via dialog, then retry with credentials.
            match passphrase::prompt_credentials(profile).await {
                Ok((username, password)) => {
                    log::info!("tray action: {method} with credentials");
                    let request = Request::new(
                        method,
                        serde_json::json!({
                            "profile": profile,
                            "kind": kind,
                            "username": username,
                            "password": password,
                        }),
                    );
                    client.request(request, VPN_TIMEOUT).await
                }
                Err(error) => {
                    log::warn!("vpn credential prompt failed: {error}");
                    return;
                }
            }
        }
        Err(error) => Err(error),
    };

    match result {
        Ok(_) => log::info!("{method} ok"),
        Err(error) => log::warn!("{method} failed: {error}"),
    }
}

/// Performs menu actions over the daemon socket, one connection per request.
async fn action_worker(
    client: Client,
    mut actions_rx: UnboundedReceiver<Action>,
    quit_tx: oneshot::Sender<()>,
) {
    while let Some(action) = actions_rx.recv().await {
        match action {
            Action::VpnToggle { profile, kind, up } => {
                vpn_toggle(&client, &profile, kind, up).await;
            }
            Action::Quit => {
                log::info!("tray action: quit");
                let _ = quit_tx.send(());
                break;
            }
            Action::ToggleAirplane => {
                log::info!("tray action: airplane toggle");
                match client
                    .request(
                        Request::new("airplane.toggle", Value::Null),
                        DEFAULT_TIMEOUT,
                    )
                    .await
                {
                    Ok(_) => log::info!("airplane toggle ok"),
                    Err(error) => log::warn!("airplane toggle failed: {error}"),
                }
            }
            Action::Scan => {
                log::info!("tray action: scan");
                match client
                    .request(Request::new("wifi.scan", Value::Null), SCAN_TIMEOUT)
                    .await
                {
                    Ok(_) => log::info!("wifi scan ok"),
                    Err(error) => log::warn!("wifi scan failed: {error}"),
                }
            }
            Action::Disconnect => {
                log::info!("tray action: disconnect");
                match client
                    .request(
                        Request::new("wifi.disconnect", Value::Null),
                        DEFAULT_TIMEOUT,
                    )
                    .await
                {
                    Ok(_) => log::info!("wifi disconnect ok"),
                    Err(error) => log::warn!("wifi disconnect failed: {error}"),
                }
            }
            Action::OpenPortal(url) => {
                log::info!("tray action: open portal {url}");
                // xdg-open may wait for the browser; do not hold up other
                // actions meanwhile.
                tokio::spawn(async move {
                    if let Err(error) = portal::open(&url).await {
                        log::warn!("opening the portal failed: {error}");
                    }
                });
            }
            Action::Connect(ssid) => {
                log::info!("tray action: connect ssid={ssid}");
                match connect_wifi(&client, &ssid).await {
                    Ok(()) => log::info!("wifi connect to {ssid} ok"),
                    Err(error) => log::warn!("wifi connect to {ssid} failed: {error}"),
                }
            }
            Action::Wired {
                interfaces,
                enabled,
            } => {
                log::info!("tray action: wired toggle interfaces={interfaces:?} enabled={enabled}");
                for interface in interfaces {
                    match client
                        .request(
                            Request::new(
                                "wired.toggle",
                                serde_json::json!({"interface": interface, "enabled": enabled}),
                            ),
                            DEFAULT_TIMEOUT,
                        )
                        .await
                    {
                        Ok(_) => log::info!("wired toggle ok"),
                        Err(error) => log::warn!("wired toggle failed: {error}"),
                    }
                }
            }
        }
    }
}

async fn connect_wifi(client: &Client, ssid: &str) -> Result<(), ClientError> {
    let request = Request::new("wifi.connect", serde_json::json!({"ssid": ssid}));
    match client.request(request, CONNECT_TIMEOUT).await {
        Err(error) if needs_credentials(&error) => {
            log::info!("credential required for {ssid}; opening passphrase dialog");
            let passphrase = passphrase::prompt_passphrase(ssid).await.map_err(|error| {
                log::warn!("passphrase prompt failed: {error}");
                error
            })?;

            // The passphrase lives only in this request frame and the
            // daemon's temporary credential map.
            let request = Request::new(
                "wifi.connect",
                serde_json::json!({"ssid": ssid, "passphrase": passphrase}),
            );
            client.request(request, CONNECT_TIMEOUT).await?;
            Ok(())
        }
        other => other.map(|_| ()),
    }
}

/// Whether the daemon asked for credentials before it can go on.
fn needs_credentials(error: &ClientError) -> bool {
    error.daemon_code() == Some(&ErrorCode::CredentialRequired)
}

#[cfg(test)]
mod tests {
    use super::*;
    use nettray_core::ipc::ErrorResponse;

    fn daemon_error(code: ErrorCode) -> ClientError {
        ClientError::Daemon(ErrorResponse {
            code,
            message: "message".to_string(),
        })
    }

    #[test]
    fn only_credential_required_opens_a_prompt() {
        assert!(needs_credentials(&daemon_error(
            ErrorCode::CredentialRequired
        )));
        assert!(!needs_credentials(&daemon_error(ErrorCode::InvalidParams)));
        assert!(!needs_credentials(&ClientError::DaemonUnreachable));
    }
}
