// SPDX-License-Identifier: MIT
//! Pure state → text rendering helpers.
//!
//! Shared by the ksni tray and the CLI so both present the same strings
//! (signal bars, status lines, lever labels).

use crate::types::*;
use serde::{Deserialize, Serialize};

/// Which embedded glyph the tray icon should show.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Glyph {
    Airplane,
    Wireless,
    Wired,
    Offline,
}

/// Classifies the aggregate state into the base icon glyph to render.
///
/// The base icon reflects actual connectivity, in priority order: wired
/// online > wireless (connected *or* in-flight, since that is radio
/// activity, not connectivity) > offline. Airplane mode is an overlay (see
/// [`overlay_glyph`]), because a wired link keeps working while radios are
/// blocked.
pub fn glyph(state: &NettrayState, daemon_connected: bool) -> Glyph {
    if !daemon_connected {
        return Glyph::Offline;
    }
    if wired_online(&state.wired) {
        // The wired link is the active path even while the Wi-Fi radio
        // scans, connects, or is connected (e.g. prefer_wired disabled).
        return Glyph::Wired;
    }
    match &state.wifi {
        WifiState::Connected { .. } | WifiState::Scanning | WifiState::Connecting => {
            Glyph::Wireless
        }
        WifiState::Disconnected => Glyph::Offline,
    }
}

/// The overlay glyph, if any: airplane mode while it is enabled.
pub fn overlay_glyph(state: &NettrayState) -> Option<Glyph> {
    matches!(state.airplane, AirplaneModeState::On { .. }).then_some(Glyph::Airplane)
}

/// Freedesktop icon name for the base tray icon.
///
/// Names come from nettray's own embedded icon theme (published via
/// `IconThemePath`), so they resolve regardless of the system theme.
pub fn icon_name(state: &NettrayState, daemon_connected: bool) -> &'static str {
    match glyph(state, daemon_connected) {
        Glyph::Airplane => "nettray-airplane",
        Glyph::Wireless => "nettray-wireless",
        Glyph::Wired => "nettray-wired",
        Glyph::Offline => "nettray-offline",
    }
}

/// Freedesktop icon name for the overlay tray icon.
pub fn overlay_icon_name(state: &NettrayState) -> &'static str {
    match overlay_glyph(state) {
        Some(Glyph::Airplane) => "nettray-airplane",
        _ => "",
    }
}

/// Signal bars from strongest to weakest, per the tray contract.
const BAR_CHARACTERS: [char; 4] = ['▂', '▄', '▆', '█'];

/// Maps a Wi-Fi signal (0–100) to `▂▄▆█` bars:
/// 0–10 → 0 bars, 11–30 → 1, 31–55 → 2, 56–80 → 3, 81–100 → 4.
pub fn signal_bars(signal: u8) -> String {
    let bars = match signal {
        0..=10 => 0,
        11..=30 => 1,
        31..=55 => 2,
        56..=80 => 3,
        _ => 4,
    };
    BAR_CHARACTERS[..bars].iter().collect()
}

pub fn wired_online(wired: &WiredState) -> bool {
    wired.interfaces.iter().any(|interface| interface.online)
}

pub fn wifi_status_label(wifi: &WifiState, powered: bool) -> String {
    if !powered {
        return "Wi-Fi: radio off".to_string();
    }
    match wifi {
        WifiState::Disconnected => "Wi-Fi: disconnected".to_string(),
        WifiState::Scanning => "Wi-Fi: scanning…".to_string(),
        WifiState::Connecting => "Wi-Fi: connecting…".to_string(),
        WifiState::Connected { ssid, signal, .. } => {
            let bars = signal_bars(*signal);
            if bars.is_empty() {
                format!("Wi-Fi: connected to {ssid} ({signal}%)")
            } else {
                format!("Wi-Fi: connected to {ssid} {bars} ({signal}%)")
            }
        }
    }
}

/// Text lever label: the label *is* the switch position, with a knob glyph.
///
/// `──●` = on (knob at the right end), `○──` = off (knob at the left end).
pub fn lever_label(name: &str, on: bool) -> String {
    if on {
        format!("{name}: On  ──●")
    } else {
        format!("{name}: Off ○──")
    }
}

/// Display name for a VPN profile: its name, plus its kind when another
/// profile in `vpns` has the same name (`office (WireGuard)`).
pub fn vpn_name(vpns: &[VpnState], vpn: &VpnState) -> String {
    let shared = vpns
        .iter()
        .any(|other| other.profile() == vpn.profile() && other.kind() != vpn.kind());
    if shared {
        format!("{} ({})", vpn.profile(), vpn.kind().label())
    } else {
        vpn.profile().to_string()
    }
}

/// Menu/scan label for a network: optional connected check, bars, then SSID.
pub fn network_label(network: &WifiNetwork) -> String {
    let marker = if network.connected { "✓ " } else { "" };
    let bars = signal_bars(network.signal);
    if bars.is_empty() {
        format!("{marker}{}", network.ssid)
    } else {
        format!("{marker}{bars} {}", network.ssid)
    }
}

/// Scan results sorted by signal strength, strongest first (stable).
pub fn sorted_networks(networks: &[WifiNetwork]) -> Vec<WifiNetwork> {
    let mut sorted = networks.to_vec();
    sorted.sort_by_key(|network| std::cmp::Reverse(network.signal));
    sorted
}

/// Human-readable security description for a scan line.
pub fn security_label(security: &WifiSecurity) -> &'static str {
    match security {
        WifiSecurity::Open => "open",
        WifiSecurity::Wep => "wep",
        WifiSecurity::Psk => "psk",
        WifiSecurity::Wpa8021x => "8021x",
    }
}
