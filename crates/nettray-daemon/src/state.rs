// SPDX-License-Identifier: MIT
use std::sync::Arc;

use nettray_core::config::WiredConfig;
use nettray_core::ipc::{ErrorCode, Request, Response};
use nettray_core::state::StateHub;
use nettray_core::types::{AirplaneModeState, NettrayState, WifiStatus, WiredState};
use tokio::sync::{Mutex, mpsc, watch};

use nettray_core::state::StateSnapshot;

use crate::actions::airplane::AirplaneMode;
use crate::backends::wifi_iwd::{IwdWifiBackend, WifiBackend};
use crate::backends::wired::WiredBackend;

pub(crate) type SharedDaemonState = Arc<Mutex<DaemonState>>;

pub(crate) struct DaemonState {
    state: NettrayState,
    events: StateHub,
    airplane: AirplaneMode,
    wifi: Box<dyn WifiBackend>,
    wired: WiredBackend,
}

impl DaemonState {
    pub(crate) fn subscribe(&self) -> watch::Receiver<StateSnapshot> {
        self.events.subscribe()
    }

    pub(crate) async fn new(wired: &WiredConfig) -> Result<Self, std::io::Error> {
        let airplane = AirplaneMode::new()?;
        airplane.restore()?;
        let wifi = IwdWifiBackend::new().await?;
        let wired = WiredBackend::new(wired).await?;
        let state = NettrayState::default();

        Ok(Self {
            events: StateHub::new(state.clone()),
            state,
            airplane,
            wifi: Box::new(wifi),
            wired,
        })
    }

    pub(crate) async fn refresh_state(&mut self) -> Result<(), std::io::Error> {
        self.refresh_wifi().await?;
        self.refresh_airplane().await?;
        self.refresh_wired().await?;
        self.publish_state();
        Ok(())
    }

    fn apply_wifi_status(&mut self, status: &WifiStatus) {
        self.state.wifi = status.state.clone();
        self.state.wifi_networks = status.networks.clone();
        self.state.wifi_powered = status.powered;
    }

    async fn refresh_wifi(&mut self) -> Result<WifiStatus, std::io::Error> {
        let wifi = self.wifi.status().await?;
        self.apply_wifi_status(&wifi);
        Ok(wifi)
    }

    async fn refresh_airplane(&mut self) -> Result<AirplaneModeState, std::io::Error> {
        let airplane = self.airplane.status()?;
        self.state.airplane = airplane.clone();
        Ok(airplane)
    }

    pub(crate) async fn refresh_wired(&mut self) -> Result<WiredState, std::io::Error> {
        let wired = self.wired.get_state_async().await?;
        self.state.wired = wired.clone();
        Ok(wired)
    }

    fn publish_state(&mut self) {
        self.events.publish(self.state.clone());
    }

    pub(crate) async fn spawn_wired_monitor(
        state: &SharedDaemonState,
    ) -> Result<(), std::io::Error> {
        let (events, mut updates) = mpsc::unbounded_channel();
        state
            .lock()
            .await
            .wired
            .spawn_property_monitor(events)
            .await?;

        let state = Arc::clone(state);
        tokio::spawn(async move {
            while updates.recv().await.is_some() {
                let mut daemon = state.lock().await;
                match daemon.refresh_wired().await {
                    Ok(_) => daemon.publish_state(),
                    Err(error) => log::warn!("wired refresh failed: {error}"),
                }
            }
        });

        Ok(())
    }

    pub(crate) async fn spawn_wifi_monitor(
        state: &SharedDaemonState,
    ) -> Result<(), std::io::Error> {
        let (events, mut updates) = mpsc::unbounded_channel();
        state
            .lock()
            .await
            .wifi
            .spawn_property_monitor(events)
            .await?;

        let state = Arc::clone(state);
        tokio::spawn(async move {
            while updates.recv().await.is_some() {
                let mut daemon = state.lock().await;
                match daemon.refresh_wifi().await {
                    Ok(_) => daemon.publish_state(),
                    Err(error) => log::warn!("wifi refresh failed: {error}"),
                }
            }
        });

        Ok(())
    }

    async fn handle_request(&mut self, req: Request) -> Response {
        match req.method.as_str() {
            "daemon.status" => Response::success(
                req.id,
                serde_json::json!({
                    "status": "running",
                    "version": env!("CARGO_PKG_VERSION")
                }),
            ),
            "wifi.scan" => match self.wifi.scan().await {
                Ok(status) => {
                    self.apply_wifi_status(&status);
                    self.publish_state();
                    match serde_json::to_value(&status) {
                        Ok(value) => Response::success(req.id, value),
                        Err(error) => {
                            Response::error(req.id, ErrorCode::InternalError, error.to_string())
                        }
                    }
                }
                Err(error) => {
                    log::error!("wifi.scan failed: {}", error);
                    Response::error(req.id, ErrorCode::InternalError, error.to_string())
                }
            },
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
                match self.wifi.connect(ssid, passphrase).await {
                    Ok(status) => {
                        self.apply_wifi_status(&status);
                        self.publish_state();
                        match serde_json::to_value(&status) {
                            Ok(value) => Response::success(req.id, value),
                            Err(error) => {
                                Response::error(req.id, ErrorCode::InternalError, error.to_string())
                            }
                        }
                    }
                    Err(error) => {
                        log::error!("wifi.connect failed: {}", error);
                        Response::error(req.id, wifi_error_code(&error), error.to_string())
                    }
                }
            }
            "wifi.disconnect" => match self.wifi.disconnect().await {
                Ok(status) => {
                    self.apply_wifi_status(&status);
                    self.publish_state();
                    match serde_json::to_value(&status) {
                        Ok(value) => Response::success(req.id, value),
                        Err(error) => {
                            Response::error(req.id, ErrorCode::InternalError, error.to_string())
                        }
                    }
                }
                Err(error) => {
                    log::error!("wifi.disconnect failed: {}", error);
                    Response::error(req.id, ErrorCode::InternalError, error.to_string())
                }
            },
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
                match self.wifi.set_powered(enabled).await {
                    Ok(status) => {
                        self.apply_wifi_status(&status);
                        self.publish_state();
                        match serde_json::to_value(&status) {
                            Ok(value) => Response::success(req.id, value),
                            Err(error) => {
                                Response::error(req.id, ErrorCode::InternalError, error.to_string())
                            }
                        }
                    }
                    Err(error) => {
                        log::error!("wifi.power failed: {}", error);
                        Response::error(req.id, wifi_error_code(&error), error.to_string())
                    }
                }
            }
            "wifi.autoconnect" => match self.wifi.autoconnect().await {
                Ok(status) => {
                    self.apply_wifi_status(&status);
                    self.publish_state();
                    match serde_json::to_value(&status) {
                        Ok(value) => Response::success(req.id, value),
                        Err(error) => {
                            Response::error(req.id, ErrorCode::InternalError, error.to_string())
                        }
                    }
                }
                Err(error) => {
                    log::error!("wifi.autoconnect failed: {}", error);
                    Response::error(req.id, wifi_error_code(&error), error.to_string())
                }
            },
            "state.get" => match self.refresh_state().await {
                Ok(()) => {
                    let snapshot = self.events.current();
                    match serde_json::to_value(&snapshot) {
                        Ok(value) => Response::success(req.id, value),
                        Err(error) => {
                            Response::error(req.id, ErrorCode::InternalError, error.to_string())
                        }
                    }
                }
                Err(error) => {
                    log::error!("state.get failed: {}", error);
                    Response::error(req.id, ErrorCode::InternalError, error.to_string())
                }
            },
            "airplane.on" => match self.airplane.on() {
                Ok(_) => match self.refresh_airplane().await {
                    Ok(_) => {
                        self.publish_state();
                        Response::success(req.id, serde_json::json!({"result": "ok"}))
                    }
                    Err(error) => {
                        log::error!("airplane.on state refresh failed: {}", error);
                        Response::error(req.id, ErrorCode::InternalError, error.to_string())
                    }
                },
                Err(e) => {
                    log::error!("airplane.on failed: {}", e);
                    Response::error(req.id, ErrorCode::InternalError, e.to_string())
                }
            },
            "airplane.off" => match self.airplane.off() {
                Ok(_) => match self.refresh_airplane().await {
                    Ok(_) => {
                        self.publish_state();
                        Response::success(req.id, serde_json::json!({"result": "ok"}))
                    }
                    Err(error) => {
                        log::error!("airplane.off state refresh failed: {}", error);
                        Response::error(req.id, ErrorCode::InternalError, error.to_string())
                    }
                },
                Err(e) => {
                    log::error!("airplane.off failed: {}", e);
                    Response::error(req.id, ErrorCode::InternalError, e.to_string())
                }
            },
            "airplane.toggle" => match self.airplane.toggle() {
                Ok(_) => match self.refresh_airplane().await {
                    Ok(_) => {
                        self.publish_state();
                        Response::success(req.id, serde_json::json!({"result": "ok"}))
                    }
                    Err(error) => {
                        log::error!("airplane.toggle state refresh failed: {}", error);
                        Response::error(req.id, ErrorCode::InternalError, error.to_string())
                    }
                },
                Err(e) => {
                    log::error!("airplane.toggle failed: {}", e);
                    Response::error(req.id, ErrorCode::InternalError, e.to_string())
                }
            },
            "airplane.status" => match self.refresh_airplane().await {
                Ok(status) => {
                    self.publish_state();
                    match serde_json::to_value(&status) {
                        Ok(value) => Response::success(req.id, value),
                        Err(error) => {
                            Response::error(req.id, ErrorCode::InternalError, error.to_string())
                        }
                    }
                }
                Err(e) => {
                    log::error!("airplane.status failed: {}", e);
                    Response::error(req.id, ErrorCode::InternalError, e.to_string())
                }
            },
            "wired.status" => match self.refresh_wired().await {
                Ok(state) => {
                    self.publish_state();
                    match serde_json::to_value(&state) {
                        Ok(value) => Response::success(req.id, value),
                        Err(error) => {
                            Response::error(req.id, ErrorCode::InternalError, error.to_string())
                        }
                    }
                }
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
                let enabled = req
                    .params
                    .get("enabled")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(true);
                log::info!(
                    "wired.toggle called with interface={}, enabled={}",
                    interface,
                    enabled
                );
                match self.wired.toggle_interface(interface, enabled).await {
                    Ok(_) => match self.refresh_wired().await {
                        Ok(_) => {
                            self.publish_state();
                            Response::success(req.id, serde_json::json!({"result": "ok"}))
                        }
                        Err(error) => {
                            log::error!("wired.toggle state refresh failed: {}", error);
                            Response::error(req.id, ErrorCode::InternalError, error.to_string())
                        }
                    },
                    Err(e) => Response::error(req.id, ErrorCode::InternalError, e.to_string()),
                }
            }
            _ => Response::error(
                req.id,
                ErrorCode::MethodNotFound,
                format!("Uknown method: {}", req.method),
            ),
        }
    }
}

fn wifi_error_code(error: &std::io::Error) -> ErrorCode {
    match error.kind() {
        std::io::ErrorKind::PermissionDenied => ErrorCode::CredentialRequired,
        std::io::ErrorKind::Unsupported => ErrorCode::UnsupportedSecurity,
        _ => ErrorCode::InternalError,
    }
}

pub(crate) async fn dispatch(state: SharedDaemonState, request: Request) -> Response {
    let mut state_guard = state.lock().await;
    state_guard.handle_request(request).await
}
