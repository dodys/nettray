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
    /// Wi-Fi fan with `level` lit parts (1 = the dot only, 4 = every arc).
    /// `vpn` adds the lock badge.
    Wireless {
        level: u8,
        vpn: bool,
    },
    /// Ethernet jack; `vpn` adds the lock badge.
    Wired {
        vpn: bool,
    },
    Offline,
}

impl Glyph {
    /// Every glyph the tray can show, for installing the icon theme.
    pub const ALL: [Glyph; 12] = [
        Glyph::Airplane,
        Glyph::Offline,
        Glyph::Wired { vpn: false },
        Glyph::Wired { vpn: true },
        Glyph::Wireless {
            level: 1,
            vpn: false,
        },
        Glyph::Wireless {
            level: 2,
            vpn: false,
        },
        Glyph::Wireless {
            level: 3,
            vpn: false,
        },
        Glyph::Wireless {
            level: 4,
            vpn: false,
        },
        Glyph::Wireless {
            level: 1,
            vpn: true,
        },
        Glyph::Wireless {
            level: 2,
            vpn: true,
        },
        Glyph::Wireless {
            level: 3,
            vpn: true,
        },
        Glyph::Wireless {
            level: 4,
            vpn: true,
        },
    ];

    /// Freedesktop icon name of the glyph in nettray's embedded icon theme.
    pub fn icon_name(self) -> &'static str {
        match self {
            Glyph::Airplane => "nettray-airplane",
            Glyph::Offline => "nettray-offline",
            Glyph::Wired { vpn: false } => "nettray-wired",
            Glyph::Wired { vpn: true } => "nettray-wired-vpn",
            Glyph::Wireless { level, vpn } => match (level.clamp(1, 4), vpn) {
                (1, false) => "nettray-wireless-1",
                (2, false) => "nettray-wireless-2",
                (3, false) => "nettray-wireless-3",
                (_, false) => "nettray-wireless-4",
                (1, true) => "nettray-wireless-1-vpn",
                (2, true) => "nettray-wireless-2-vpn",
                (3, true) => "nettray-wireless-3-vpn",
                (_, true) => "nettray-wireless-4-vpn",
            },
        }
    }
}

/// Classifies the aggregate state into the base icon glyph to render.
///
/// The base icon reflects actual connectivity, in priority order: wired
/// online > wireless (connected *or* in-flight, since that is radio
/// activity, not connectivity) > offline. Airplane mode is an overlay (see
/// [`overlay_glyph`]), because a wired link keeps working while radios are
/// blocked. While a VPN is up, the wired and wireless glyphs carry a lock.
pub fn glyph(state: &NettrayState, daemon_connected: bool) -> Glyph {
    if !daemon_connected {
        return Glyph::Offline;
    }
    let vpn = vpn_up(state);
    if wired_online(&state.wired) {
        // The wired link is the active path even while the Wi-Fi radio
        // scans, connects, or is connected (e.g. prefer_wired disabled).
        return Glyph::Wired { vpn };
    }
    match &state.wifi {
        WifiState::Connected { signal, .. } => Glyph::Wireless {
            level: icon_level(*signal),
            vpn,
        },
        WifiState::Scanning | WifiState::Connecting => {
            // iwd reports a connected station that is scanning as
            // Scanning; keep its level from the network list so the icon
            // does not jump during every scan.
            let level = state
                .wifi_networks
                .iter()
                .find(|network| network.connected)
                .map_or(4, |network| icon_level(network.signal));
            Glyph::Wireless { level, vpn }
        }
        WifiState::Disconnected => Glyph::Offline,
    }
}

/// Lit parts of the Wi-Fi icon: the menu's signal bars, with at least the
/// dot lit.
fn icon_level(signal: u8) -> u8 {
    bar_count(signal).max(1)
}

/// Whether any VPN profile is up.
pub fn vpn_up(state: &NettrayState) -> bool {
    state
        .vpns
        .iter()
        .any(|vpn| matches!(vpn, VpnState::Up { .. }))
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
    glyph(state, daemon_connected).icon_name()
}

/// Freedesktop icon name for the overlay tray icon.
pub fn overlay_icon_name(state: &NettrayState) -> &'static str {
    overlay_glyph(state).map_or("", Glyph::icon_name)
}

/// Signal bars from strongest to weakest, per the tray contract.
const BAR_CHARACTERS: [char; 4] = ['▂', '▄', '▆', '█'];

/// Maps a Wi-Fi signal (0–100) to `▂▄▆█` bars:
/// 0–10 → 0 bars, 11–30 → 1, 31–55 → 2, 56–80 → 3, 81–100 → 4.
pub fn signal_bars(signal: u8) -> String {
    BAR_CHARACTERS[..usize::from(bar_count(signal))]
        .iter()
        .collect()
}

fn bar_count(signal: u8) -> u8 {
    match signal {
        0..=10 => 0,
        11..=30 => 1,
        31..=55 => 2,
        56..=80 => 3,
        _ => 4,
    }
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
        WifiState::Connected {
            ssid,
            signal,
            portal,
        } => {
            let bars = signal_bars(*signal);
            let mut label = if bars.is_empty() {
                format!("Wi-Fi: connected to {ssid} ({signal}%)")
            } else {
                format!("Wi-Fi: connected to {ssid} {bars} ({signal}%)")
            };
            if matches!(portal, PortalState::Captive { .. }) {
                label.push_str(", sign-in required");
            }
            label
        }
    }
}

/// The captive portal's sign-in URL, while the Wi-Fi network has one.
pub fn portal_url(state: &NettrayState) -> Option<&str> {
    match &state.wifi {
        WifiState::Connected {
            portal: PortalState::Captive { url },
            ..
        } => Some(url),
        _ => None,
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

/// Saved networks sorted by name, then security, as iwd's `known-networks`
/// names them.
pub fn sorted_known_networks(networks: &[KnownWifiNetwork]) -> Vec<KnownWifiNetwork> {
    let mut sorted = networks.to_vec();
    sorted.sort_by(|left, right| {
        left.name
            .cmp(&right.name)
            .then(left.security.cmp(&right.security))
    });
    sorted
}

/// Security of a saved network, in iwd's words.
pub fn known_security_label(security: KnownWifiSecurity) -> &'static str {
    match security {
        KnownWifiSecurity::Open => "open",
        KnownWifiSecurity::Psk => "psk",
        KnownWifiSecurity::Wpa8021x => "8021x",
        KnownWifiSecurity::Hotspot => "hotspot",
    }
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
