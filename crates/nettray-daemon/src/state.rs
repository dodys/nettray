// SPDX-License-Identifier: MIT
use std::sync::Arc;

use nettray_core::ipc::{ErrorCode, Request, Response};
use nettray_core::state::{StateHub, StateSnapshot};
use nettray_core::types::NettrayState;
use tokio::sync::{Mutex, watch};

pub(crate) type SharedDaemonState = Arc<Mutex<DaemonState>>;

pub(crate) struct DaemonState {
    state: NettrayState,
    events: StateHub,
}

impl DaemonState {
    pub(crate) fn subscribe(&self) -> watch::Receiver<StateSnapshot> {
        self.events.subscribe()
    }

    pub(crate) fn new() -> Self {
        let state = NettrayState::default();

        Self {
            events: StateHub::new(state.clone()),
            state,
        }
    }

    pub(crate) async fn refresh_state(&mut self) -> Result<(), std::io::Error> {
        self.publish_state();
        Ok(())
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
                Err(error) => Response::error(req.id, ErrorCode::InternalError, error.to_string()),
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
