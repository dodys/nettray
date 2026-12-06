// SPDX-License-Identifier: MIT
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub enum PortalState {
    None,
    Captive { url: String },
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub enum WifiSecurity {
    Open,
    Wep,
    Psk,
    #[serde(rename = "8021x")]
    Wpa8021x,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct WifiNetwork {
    pub path: String,
    pub ssid: String,
    pub security: WifiSecurity,
    pub signal: u8,
    pub known: bool,
    pub connected: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct WifiStatus {
    pub state: WifiState,
    pub networks: Vec<WifiNetwork>,
    /// Whether the Wi-Fi radio is powered on (iwd adapter power).
    pub powered: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub enum WifiState {
    Disconnected,
    Scanning,
    Connecting,
    Connected {
        ssid: String,
        portal: PortalState,
        signal: u8,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct WiredInterface {
    pub index: u32,
    pub name: String,
    pub operational_state: String,
    pub carrier_state: String,
    pub online_state: String,
    pub administrative_state: String,
    pub online: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Default)]
pub struct WiredState {
    pub interfaces: Vec<WiredInterface>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub enum VpnKind {
    WireGuard,
    OpenVPN,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub enum VpnState {
    Down { profile: String },
    Up { profile: String, kind: VpnKind },
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub enum AirplaneModeState {
    Off,
    On { was_blocked_before: bool },
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct NettrayState {
    pub wifi: WifiState,
    pub wifi_networks: Vec<WifiNetwork>,
    pub wifi_powered: bool,
    pub wired: WiredState,
    pub vpns: Vec<VpnState>,
    pub airplane: AirplaneModeState,
}

impl Default for NettrayState {
    fn default() -> Self {
        Self {
            wifi: WifiState::Disconnected,
            wifi_networks: Vec::new(),
            wifi_powered: true,
            wired: WiredState::default(),
            vpns: Vec::new(),
            airplane: AirplaneModeState::Off,
        }
    }
}
