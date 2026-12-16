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

/// The security of a saved network. iwd saves no WEP networks, and saves
/// Hotspot 2.0 networks from provisioning files.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, PartialOrd, Ord)]
pub enum KnownWifiSecurity {
    Open,
    Psk,
    #[serde(rename = "8021x")]
    Wpa8021x,
    Hotspot,
}

/// A network iwd has saved: it connects to it without asking again.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct KnownWifiNetwork {
    /// The SSID, or a Hotspot 2.0 network's name from its provisioning file.
    pub name: String,
    pub security: KnownWifiSecurity,
    pub hidden: bool,
    /// Whether iwd may join it on its own when it is in range.
    pub autoconnect: bool,
    /// When it was last connected (ISO 8601); `None` if never.
    pub last_connected: Option<String>,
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

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum VpnKind {
    WireGuard,
    OpenVPN,
}

impl VpnKind {
    /// Human-readable name, as serialized on the wire.
    pub fn label(self) -> &'static str {
        match self {
            VpnKind::WireGuard => "WireGuard",
            VpnKind::OpenVPN => "OpenVPN",
        }
    }
}

/// One VPN profile's state. A profile is identified by its kind *and* its
/// name: a WireGuard and an OpenVPN profile may share a name.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub enum VpnState {
    Down { profile: String, kind: VpnKind },
    Up { profile: String, kind: VpnKind },
}

impl VpnState {
    pub fn profile(&self) -> &str {
        match self {
            VpnState::Down { profile, .. } | VpnState::Up { profile, .. } => profile,
        }
    }

    pub fn kind(&self) -> VpnKind {
        match self {
            VpnState::Down { kind, .. } | VpnState::Up { kind, .. } => *kind,
        }
    }

    pub fn is_up(&self) -> bool {
        matches!(self, VpnState::Up { .. })
    }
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
