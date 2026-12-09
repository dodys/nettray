// SPDX-License-Identifier: MIT
use std::future::Future;
use std::io;
use std::pin::Pin;
use std::sync::{Arc, Mutex as StdMutex, PoisonError};
use std::time::{Duration, Instant};

use nettray_core::config::Config;
use nettray_core::ipc::{ErrorCode, Request, Response};
use nettray_core::state::StateHub;
use nettray_core::types::{
    AirplaneModeState, NettrayState, VpnKind, VpnState, WifiState, WifiStatus, WiredState,
};
use serde::Serialize;
use tokio::sync::{Mutex, mpsc, watch};

use nettray_core::state::StateSnapshot;

use crate::actions::airplane::{AirplaneControl, AirplaneMode};
use crate::backends::openvpn::OpenvpnBackend;
use crate::backends::vpn::{VpnCredentials, VpnRegistry};
use crate::backends::wifi_iwd::{IwdWifiBackend, WifiBackend};
use crate::backends::wired::{WiredBackend, WiredControl};
use crate::backends::wireguard::WireguardBackend;
use crate::prefer_wired::{Action as PreferWiredAction, PreferWired, wired_routable};

pub(crate) type SharedDaemonState = Arc<DaemonState>;

/// How long a monitor waits after a backend signal before refreshing. iwd
/// and networkd send one `PropertiesChanged` per changed property, so a
/// single transition arrives as a burst; the burst costs one refresh.
const COALESCE_WINDOW: Duration = Duration::from_millis(50);

/// The daemon: backends, the state model and the state hub.
///
/// There is no lock around the whole daemon. Backend calls run without
/// holding the state model, so a slow operation (a Wi-Fi scan, an OpenVPN
/// handshake) does not block `state.get`, status requests, the monitors or
/// the other backends. Operations that change one backend are serialised by
/// that backend's `*_ops` lock, so two clients cannot interleave them.
pub(crate) struct DaemonState {
    /// The state model. Locked only to apply a backend result and publish
    /// it, never across a backend call.
    state: StdMutex<NettrayState>,
    events: StateHub,
    airplane: Box<dyn AirplaneControl>,
    wifi: Box<dyn WifiBackend>,
    wired: Box<dyn WiredControl>,
    vpn: VpnRegistry,
    airplane_ops: Mutex<()>,
    wifi_ops: Mutex<()>,
    wired_ops: Mutex<()>,
    vpn_ops: Mutex<()>,
    prefer_wired: Mutex<PreferWiredSlot>,
}

/// The prefer-wired policy plus the debounce deadline a timer is armed for.
struct PreferWiredSlot {
    policy: PreferWired,
    armed: Option<Instant>,
}

impl DaemonState {
    pub(crate) fn subscribe(&self) -> watch::Receiver<StateSnapshot> {
        self.events.subscribe()
    }

    pub(crate) async fn new(config: &Config) -> Result<Self, io::Error> {
        let airplane = AirplaneMode::new()?;
        airplane.restore()?;
        let wifi = IwdWifiBackend::new().await?;
        let wired = WiredBackend::new(&config.wired).await?;
        let vpn = VpnRegistry::new(vec![
            Box::new(OpenvpnBackend::new(config.openvpn.config_dir.clone())),
            Box::new(WireguardBackend::new(config.wireguard.config_dir.clone())),
        ]);
        // Re-attach to tunnels still running from a previous lifetime, so
        // the first published state already shows them up.
        if let Err(error) = vpn.adopt_orphans().await {
            log::warn!("vpn adoption failed: {error}");
        }

        Ok(Self::from_parts(
            Box::new(wifi),
            Box::new(wired),
            vpn,
            Box::new(airplane),
            PreferWired::new(config.prefer_wired.enabled),
        ))
    }

    /// Builds a daemon around injected backends — the fake-backend
    /// integration harness.
    #[cfg(test)]
    pub(crate) fn with_backends(
        wifi: Box<dyn WifiBackend>,
        wired: Box<dyn WiredControl>,
        vpn: VpnRegistry,
        airplane: Box<dyn AirplaneControl>,
        prefer_wired: PreferWired,
    ) -> Self {
        Self::from_parts(wifi, wired, vpn, airplane, prefer_wired)
    }

    fn from_parts(
        wifi: Box<dyn WifiBackend>,
        wired: Box<dyn WiredControl>,
        vpn: VpnRegistry,
        airplane: Box<dyn AirplaneControl>,
        prefer_wired: PreferWired,
    ) -> Self {
        Self {
            state: StdMutex::new(NettrayState::default()),
            events: StateHub::new(NettrayState::default()),
            airplane,
            wifi,
            wired,
            vpn,
            airplane_ops: Mutex::new(()),
            wifi_ops: Mutex::new(()),
            wired_ops: Mutex::new(()),
            vpn_ops: Mutex::new(()),
            prefer_wired: Mutex::new(PreferWiredSlot {
                policy: prefer_wired,
                armed: None,
            }),
        }
    }

    /// Applies a change to the state model and publishes the result. An
    /// unchanged state keeps its revision and wakes nobody.
    fn update(&self, apply: impl FnOnce(&mut NettrayState)) {
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        apply(&mut state);
        self.events.publish(state.clone());
    }

    /// Refreshes every backend and publishes the result.
    ///
    /// A backend that fails to answer keeps its last known section and the
    /// failure is logged: one unavailable service must not hide the others.
    pub(crate) async fn refresh_state(self: &Arc<Self>) {
        let (wifi, airplane, wired, vpns) = tokio::join!(
            self.wifi.status(),
            async { self.airplane.status() },
            self.wired.get_state(),
            self.vpn.status(),
        );

        self.update(|state| {
            match wifi {
                Ok(status) => apply_wifi_status(state, &status),
                Err(error) => log::warn!("wifi refresh failed: {error}"),
            }
            match airplane {
                Ok(airplane) => state.airplane = airplane,
                Err(error) => log::warn!("airplane refresh failed: {error}"),
            }
            match wired {
                Ok(wired) => state.wired = wired,
                Err(error) => log::warn!("wired refresh failed: {error}"),
            }
            match vpns {
                Ok(vpns) => state.vpns = vpns,
                Err(error) => log::warn!("vpn refresh failed: {error}"),
            }
        });
        self.evaluate_prefer_wired().await;
    }

    /// Runs the prefer-wired policy and carries out the resulting action.
    ///
    /// Wired and Wi-Fi monitors both call this after their refreshes; the
    /// policy itself is a pure state machine (see `prefer_wired`). While a
    /// disconnect candidate is pending, a timer re-evaluates the policy when
    /// its debounce runs out, so the disconnect does not wait for another
    /// backend event.
    async fn evaluate_prefer_wired(self: &Arc<Self>) {
        let mut slot = self.prefer_wired.lock().await;
        let (routable, wifi_connected) = {
            let state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
            (
                wired_routable(&state.wired),
                matches!(state.wifi, WifiState::Connected { .. }),
            )
        };
        let action = slot
            .policy
            .evaluate(routable, wifi_connected, Instant::now());

        let deadline = slot.policy.deadline();
        if deadline != slot.armed {
            slot.armed = deadline;
            if let Some(deadline) = deadline {
                tokio::spawn(prefer_wired_timer(Arc::clone(self), deadline));
            }
        }

        match action {
            PreferWiredAction::None => {}
            PreferWiredAction::DisconnectWifi => {
                log::info!("prefer_wired: wired link is routable; disconnecting wifi");
                let _ops = self.wifi_ops.lock().await;
                match self.wifi.disconnect().await {
                    Ok(status) => self.update(|state| apply_wifi_status(state, &status)),
                    Err(error) => log::warn!("prefer_wired wifi disconnect failed: {error}"),
                }
            }
            PreferWiredAction::ReconnectWifi => {
                log::info!("prefer_wired: wired link went away; reconnecting wifi");
                let _ops = self.wifi_ops.lock().await;
                match self.wifi.autoconnect().await {
                    Ok(status) => self.update(|state| apply_wifi_status(state, &status)),
                    Err(error) => log::warn!("prefer_wired wifi reconnect failed: {error}"),
                }
            }
        }
    }

    async fn refresh_wifi(&self) -> io::Result<WifiStatus> {
        let wifi = self.wifi.status().await?;
        self.update(|state| apply_wifi_status(state, &wifi));
        Ok(wifi)
    }

    async fn refresh_airplane(&self) -> io::Result<AirplaneModeState> {
        let airplane = self.airplane.status()?;
        self.update(|state| state.airplane = airplane.clone());
        Ok(airplane)
    }

    async fn refresh_wired(&self) -> io::Result<WiredState> {
        let wired = self.wired.get_state().await?;
        self.update(|state| state.wired = wired.clone());
        Ok(wired)
    }

    async fn refresh_vpns(&self) -> io::Result<Vec<VpnState>> {
        let vpns = self.vpn.status().await?;
        self.update(|state| state.vpns = vpns.clone());
        Ok(vpns)
    }

    pub(crate) async fn spawn_wired_monitor(state: &SharedDaemonState) -> Result<(), io::Error> {
        let (events, updates) = mpsc::unbounded_channel();
        state.wired.spawn_property_monitor(events).await?;

        let state = Arc::clone(state);
        spawn_refresh_loop(updates, move || {
            let state = Arc::clone(&state);
            async move {
                if let Err(error) = state.refresh_wired().await {
                    log::warn!("wired refresh failed: {error}");
                }
                state.evaluate_prefer_wired().await;
            }
        });

        Ok(())
    }

    pub(crate) async fn spawn_wifi_monitor(state: &SharedDaemonState) -> Result<(), io::Error> {
        let (events, updates) = mpsc::unbounded_channel();
        state.wifi.spawn_property_monitor(events).await?;

        let state = Arc::clone(state);
        spawn_refresh_loop(updates, move || {
            let state = Arc::clone(&state);
            async move {
                if let Err(error) = state.refresh_wifi().await {
                    log::warn!("wifi refresh failed: {error}");
                }
                state.evaluate_prefer_wired().await;
            }
        });

        Ok(())
    }

    pub(crate) async fn spawn_vpn_monitor(state: &SharedDaemonState) -> Result<(), io::Error> {
        let (events, updates) = mpsc::unbounded_channel();
        state.vpn.spawn_state_monitor(events).await?;

        let state = Arc::clone(state);
        spawn_refresh_loop(updates, move || {
            let state = Arc::clone(&state);
            async move {
                if let Err(error) = state.refresh_vpns().await {
                    log::warn!("vpn refresh failed: {error}");
                }
            }
        });

        Ok(())
    }

    /// Publishes a Wi-Fi operation's result and builds its response. Called
    /// with `wifi_ops` held, so results publish in operation order.
    fn wifi_reply(&self, id: String, action: &str, result: io::Result<WifiStatus>) -> Response {
        match result {
            Ok(status) => {
                self.update(|state| apply_wifi_status(state, &status));
                json_response(id, &status)
            }
            Err(error) => {
                log::error!("{action} failed: {error}");
                Response::error(id, wifi_error_code(&error), error.to_string())
            }
        }
    }

    /// Runs one airplane operation, then publishes the refreshed state.
    async fn airplane_action(
        &self,
        id: String,
        action: &str,
        operation: impl FnOnce(&dyn AirplaneControl) -> io::Result<()>,
    ) -> Response {
        let _ops = self.airplane_ops.lock().await;
        if let Err(error) = operation(self.airplane.as_ref()) {
            log::error!("{action} failed: {error}");
            return Response::error(id, ErrorCode::InternalError, error.to_string());
        }
        match self.refresh_airplane().await {
            Ok(_) => Response::success(id, serde_json::json!({"result": "ok"})),
            Err(error) => {
                log::error!("{action} state refresh failed: {error}");
                Response::error(id, ErrorCode::InternalError, error.to_string())
            }
        }
    }

    async fn handle_request(self: &Arc<Self>, req: Request) -> Response {
        match req.method.as_str() {
            "daemon.status" => Response::success(
                req.id,
                serde_json::json!({
                    "status": "running",
                    "version": env!("CARGO_PKG_VERSION")
                }),
            ),
            "wifi.scan" => {
                let _ops = self.wifi_ops.lock().await;
                let result = self.wifi.scan().await;
                self.wifi_reply(req.id, "wifi.scan", result)
            }
            "wifi.connect" => {
                let Some(ssid) = req.params.get("ssid").and_then(|v| v.as_str()) else {
                    return Response::error(
                        req.id,
                        ErrorCode::InvalidParams,
                        "ssid parameter is required".to_string(),
                    );
                };
                let passphrase = req.params.get("passphrase").and_then(|v| v.as_str());
                log::info!("wifi.connect called with ssid={}", ssid);
                let _ops = self.wifi_ops.lock().await;
                let result = self.wifi.connect(ssid, passphrase).await;
                self.wifi_reply(req.id, "wifi.connect", result)
            }
            "wifi.disconnect" => {
                let _ops = self.wifi_ops.lock().await;
                let result = self.wifi.disconnect().await;
                self.wifi_reply(req.id, "wifi.disconnect", result)
            }
            "wifi.power" => {
                let Some(enabled) = req.params.get("enabled").and_then(|value| value.as_bool())
                else {
                    return Response::error(
                        req.id,
                        ErrorCode::InvalidParams,
                        "enabled parameter is required (boolean)".to_string(),
                    );
                };
                log::info!("wifi.power called with enabled={}", enabled);
                let _ops = self.wifi_ops.lock().await;
                let result = self.wifi.set_powered(enabled).await;
                self.wifi_reply(req.id, "wifi.power", result)
            }
            "wifi.autoconnect" => {
                let _ops = self.wifi_ops.lock().await;
                let result = self.wifi.autoconnect().await;
                self.wifi_reply(req.id, "wifi.autoconnect", result)
            }
            "vpn.status" => match self.refresh_vpns().await {
                Ok(vpns) => json_response(req.id, &vpns),
                Err(error) => {
                    log::error!("vpn.status failed: {}", error);
                    Response::error(req.id, ErrorCode::InternalError, error.to_string())
                }
            },
            "vpn.up" | "vpn.down" => {
                let up = req.method == "vpn.up";
                let Some(profile) = req.params.get("profile").and_then(|value| value.as_str())
                else {
                    return Response::error(
                        req.id,
                        ErrorCode::InvalidParams,
                        "profile parameter is required".to_string(),
                    );
                };
                let action = if up { "vpn.up" } else { "vpn.down" };
                let kind = match req.params.get("kind") {
                    None | Some(serde_json::Value::Null) => None,
                    Some(value) => match serde_json::from_value::<VpnKind>(value.clone()) {
                        Ok(kind) => Some(kind),
                        Err(_) => {
                            return Response::error(
                                req.id,
                                ErrorCode::InvalidParams,
                                "kind must be \"WireGuard\" or \"OpenVPN\"".to_string(),
                            );
                        }
                    },
                };
                log::info!("{action} called with profile={profile}, kind={kind:?}");
                let credentials = match (
                    req.params.get("username").and_then(|value| value.as_str()),
                    req.params.get("password").and_then(|value| value.as_str()),
                ) {
                    (Some(username), Some(password)) => Some(VpnCredentials {
                        username: username.to_string(),
                        password: password.to_string(),
                    }),
                    _ => None,
                };
                let _ops = self.vpn_ops.lock().await;
                let result = if up {
                    self.vpn.up(profile, kind, credentials.as_ref()).await
                } else {
                    self.vpn.down(profile, kind).await
                };
                if let Err(error) = result {
                    log::error!("{action} failed: {}", error);
                    return Response::error(req.id, vpn_error_code(&error), error.to_string());
                }
                match self.refresh_vpns().await {
                    Ok(vpns) => json_response(req.id, &vpns),
                    Err(error) => {
                        log::error!("{action} state refresh failed: {}", error);
                        Response::error(req.id, ErrorCode::InternalError, error.to_string())
                    }
                }
            }
            "state.get" => {
                self.refresh_state().await;
                json_response(req.id, &self.events.current())
            }
            "airplane.on" => {
                self.airplane_action(req.id, "airplane.on", |airplane| airplane.on())
                    .await
            }
            "airplane.off" => {
                self.airplane_action(req.id, "airplane.off", |airplane| airplane.off())
                    .await
            }
            "airplane.toggle" => {
                self.airplane_action(req.id, "airplane.toggle", |airplane| airplane.toggle())
                    .await
            }
            "airplane.status" => match self.refresh_airplane().await {
                Ok(status) => json_response(req.id, &status),
                Err(e) => {
                    log::error!("airplane.status failed: {}", e);
                    Response::error(req.id, ErrorCode::InternalError, e.to_string())
                }
            },
            "wired.status" => match self.refresh_wired().await {
                Ok(state) => json_response(req.id, &state),
                Err(e) => {
                    log::error!("wired.status failed: {}", e);
                    Response::error(req.id, ErrorCode::InternalError, e.to_string())
                }
            },
            "wired.toggle" => {
                let Some(interface) = req.params.get("interface").and_then(|v| v.as_str()) else {
                    return Response::error(
                        req.id,
                        ErrorCode::InvalidParams,
                        "interface parameter is required".to_string(),
                    );
                };
                let Some(enabled) = req.params.get("enabled").and_then(|v| v.as_bool()) else {
                    return Response::error(
                        req.id,
                        ErrorCode::InvalidParams,
                        "enabled parameter is required (boolean)".to_string(),
                    );
                };
                log::info!(
                    "wired.toggle called with interface={}, enabled={}",
                    interface,
                    enabled
                );
                let _ops = self.wired_ops.lock().await;
                if let Err(e) = self.wired.toggle_interface(interface, enabled).await {
                    return Response::error(req.id, ErrorCode::InternalError, e.to_string());
                }
                match self.refresh_wired().await {
                    Ok(_) => Response::success(req.id, serde_json::json!({"result": "ok"})),
                    Err(error) => {
                        log::error!("wired.toggle state refresh failed: {}", error);
                        Response::error(req.id, ErrorCode::InternalError, error.to_string())
                    }
                }
            }
            _ => Response::error(
                req.id,
                ErrorCode::MethodNotFound,
                format!("Unknown method: {}", req.method),
            ),
        }
    }
}

/// Re-evaluates the prefer-wired policy once `deadline` has passed. Boxed
/// because it calls back into `evaluate_prefer_wired`, which spawns it.
fn prefer_wired_timer(
    state: SharedDaemonState,
    deadline: Instant,
) -> Pin<Box<dyn Future<Output = ()> + Send>> {
    Box::pin(async move {
        tokio::time::sleep_until(tokio::time::Instant::from_std(deadline)).await;
        state.evaluate_prefer_wired().await;
    })
}

/// Runs `refresh` for every burst of backend events: after the first event
/// it waits `COALESCE_WINDOW`, drops the events that arrived meanwhile and
/// refreshes once.
fn spawn_refresh_loop<F, Fut>(mut updates: mpsc::UnboundedReceiver<()>, refresh: F)
where
    F: Fn() -> Fut + Send + 'static,
    Fut: Future<Output = ()> + Send,
{
    tokio::spawn(async move {
        while updates.recv().await.is_some() {
            tokio::time::sleep(COALESCE_WINDOW).await;
            while updates.try_recv().is_ok() {}
            refresh().await;
        }
    });
}

fn apply_wifi_status(state: &mut NettrayState, status: &WifiStatus) {
    state.wifi = status.state.clone();
    state.wifi_networks = status.networks.clone();
    state.wifi_powered = status.powered;
}

fn json_response(id: String, value: &impl Serialize) -> Response {
    match serde_json::to_value(value) {
        Ok(value) => Response::success(id, value),
        Err(error) => Response::error(id, ErrorCode::InternalError, error.to_string()),
    }
}

fn wifi_error_code(error: &io::Error) -> ErrorCode {
    match error.kind() {
        io::ErrorKind::PermissionDenied => ErrorCode::CredentialRequired,
        io::ErrorKind::Unsupported => ErrorCode::UnsupportedSecurity,
        _ => ErrorCode::InternalError,
    }
}

fn vpn_error_code(error: &io::Error) -> ErrorCode {
    match error.kind() {
        io::ErrorKind::InvalidInput => ErrorCode::InvalidParams,
        io::ErrorKind::InvalidData => ErrorCode::InvalidParams,
        io::ErrorKind::PermissionDenied => ErrorCode::CredentialRequired,
        _ => ErrorCode::InternalError,
    }
}

pub(crate) async fn dispatch(state: SharedDaemonState, request: Request) -> Response {
    state.handle_request(request).await
}
