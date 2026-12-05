// SPDX-License-Identifier: MIT
use serde::{Deserialize, Serialize};
use uuid::Uuid;

pub const IPC_VERSION: u32 = 1;
pub const DEFAULT_SOCKET_PATH: &str = "/run/nettray/nettray.sock";

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Request {
    pub v: u32,
    pub id: String,
    pub method: String,
    pub params: serde_json::Value,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Response {
    pub v: u32,
    pub id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub result: Option<serde_json::Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<ErrorResponse>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ErrorResponse {
    pub code: ErrorCode,
    pub message: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ErrorCode {
    DaemonUnreachable,
    VersionMismatch,
    MethodNotFound,
    InvalidParams,
    CredentialRequired,
    UnsupportedSecurity,
    InternalError,
}

impl std::fmt::Display for ErrorCode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ErrorCode::DaemonUnreachable => write!(f, "daemon_unreachable"),
            ErrorCode::VersionMismatch => write!(f, "version_mismatch"),
            ErrorCode::MethodNotFound => write!(f, "method_not_found"),
            ErrorCode::InvalidParams => write!(f, "invalid_params"),
            ErrorCode::CredentialRequired => write!(f, "credential_required"),
            ErrorCode::UnsupportedSecurity => write!(f, "unsupported_security"),
            ErrorCode::InternalError => write!(f, "internal_error"),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Event {
    pub v: u32,
    pub event: String,
    pub data: serde_json::Value,
}

impl Request {
    pub fn new(method: &str, params: serde_json::Value) -> Self {
        Self {
            v: IPC_VERSION,
            id: Uuid::new_v4().to_string(),
            method: method.to_string(),
            params,
        }
    }
}

impl Response {
    pub fn success(id: String, result: serde_json::Value) -> Self {
        Self {
            v: IPC_VERSION,
            id,
            result: Some(result),
            error: None,
        }
    }

    pub fn error(id: String, code: ErrorCode, message: String) -> Self {
        Self {
            v: IPC_VERSION,
            id,
            result: None,
            error: Some(ErrorResponse { code, message }),
        }
    }
}

impl Event {
    pub fn new(event: &str, data: serde_json::Value) -> Self {
        Self {
            v: IPC_VERSION,
            event: event.to_string(),
            data,
        }
    }
}
