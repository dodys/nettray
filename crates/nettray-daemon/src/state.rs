// SPDX-License-Identifier: MIT
use std::sync::Arc;

use nettray_core::ipc::{ErrorCode, Request, Response};
use nettray_core::state::{StateHub, StateSnapshot};
use nettray_core::types::{AirplaneModeState, NettrayState};
use tokio::sync::{Mutex, watch};

use crate::actions::airplane::AirplaneMode;

pub(crate) type SharedDaemonState = Arc<Mutex<DaemonState>>;

pub(crate) struct DaemonState {
    state: NettrayState,
    events: StateHub,
    airplane: AirplaneMode,
}

impl DaemonState {
    pub(crate) fn subscribe(&self) -> watch::Receiver<StateSnapshot> {
        self.events.subscribe()
    }

    pub(crate) async fn new() -> Result<Self, std::io::Error> {
        let airplane = AirplaneMode::new()?;
        airplane.restore()?;
        let state = NettrayState::default();

        Ok(Self {
            events: StateHub::new(state.clone()),
            state,
            airplane,
        })
    }

    pub(crate) async fn refresh_state(&mut self) -> Result<(), std::io::Error> {
        self.refresh_airplane().await?;
        self.publish_state();
        Ok(())
    }

    async fn refresh_airplane(&mut self) -> Result<AirplaneModeState, std::io::Error> {
        let airplane = self.airplane.status()?;
        self.state.airplane = airplane.clone();
        Ok(airplane)
    }

    fn publish_state(&mut self) {
        self.events.publish(self.state.clone());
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
            _ => Response::error(
                req.id,
                ErrorCode::MethodNotFound,
                format!("Uknown method: {}", req.method),
            ),
        }
    }
}

pub(crate) async fn dispatch(state: SharedDaemonState, request: Request) -> Response {
    let mut state_guard = state.lock().await;
    state_guard.handle_request(request).await
}
