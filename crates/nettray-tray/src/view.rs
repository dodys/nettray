// SPDX-License-Identifier: MIT
use nettray_core::types::{AirplaneModeState, NettrayState, WifiNetwork, WifiState, WiredState};

/// Which embedded glyph the tray icon should show.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Glyph {
    Airplane,
    Wireless,
    Wired,
    Offline,
}

/// Classifies the aggregate state into the base icon glyph to render.
///
/// The base icon reflects actual connectivity only; airplane mode is an
/// overlay (see [`overlay_glyph`]), because a wired link keeps working while
/// radios are blocked.
pub fn glyph(state: &NettrayState, daemon_connected: bool) -> Glyph {
    if !daemon_connected {
        return Glyph::Offline;
    }
    match &state.wifi {
        WifiState::Connected { .. } | WifiState::Scanning | WifiState::Connecting => {
            Glyph::Wireless
        }
        WifiState::Disconnected => {
            if wired_online(&state.wired) {
                Glyph::Wired
            } else {
                Glyph::Offline
            }
        }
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

/// Menu label for a scan result: optional connected check, bars, then SSID.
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

#[cfg(test)]
mod tests {
    use super::*;
    use nettray_core::types::{PortalState, WifiSecurity, WiredInterface};

    fn network(ssid: &str, signal: u8, connected: bool) -> WifiNetwork {
        WifiNetwork {
            path: format!("/net/connman/iwd/phy0/1/{ssid}"),
            ssid: ssid.to_string(),
            security: WifiSecurity::Psk,
            signal,
            known: true,
            connected,
        }
    }

    #[test]
    fn signal_bars_follow_the_documented_thresholds() {
        assert_eq!(signal_bars(0), "");
        assert_eq!(signal_bars(10), "");
        assert_eq!(signal_bars(11), "▂");
        assert_eq!(signal_bars(30), "▂");
        assert_eq!(signal_bars(31), "▂▄");
        assert_eq!(signal_bars(55), "▂▄");
        assert_eq!(signal_bars(56), "▂▄▆");
        assert_eq!(signal_bars(80), "▂▄▆");
        assert_eq!(signal_bars(81), "▂▄▆█");
        assert_eq!(signal_bars(100), "▂▄▆█");
    }

    #[test]
    fn airplane_mode_becomes_an_overlay_not_the_base_icon() {
        let mut state = NettrayState {
            wifi: WifiState::Connected {
                ssid: "test".to_string(),
                portal: PortalState::None,
                signal: 90,
            },
            airplane: AirplaneModeState::On {
                was_blocked_before: false,
            },
            ..Default::default()
        };

        // Base icon reflects connectivity; airplane is the overlay.
        assert_eq!(glyph(&state, true), Glyph::Wireless);
        assert_eq!(icon_name(&state, true), "nettray-wireless");
        assert_eq!(overlay_glyph(&state), Some(Glyph::Airplane));
        assert_eq!(overlay_icon_name(&state), "nettray-airplane");

        // Airplane mode off clears the overlay.
        state.airplane = AirplaneModeState::Off;
        assert_eq!(overlay_glyph(&state), None);
        assert_eq!(overlay_icon_name(&state), "");
    }

    #[test]
    fn wired_connectivity_beats_the_airplane_overlay_for_the_base_icon() {
        let state = NettrayState {
            airplane: AirplaneModeState::On {
                was_blocked_before: false,
            },
            wired: WiredState {
                interfaces: vec![WiredInterface {
                    index: 2,
                    name: "eth0".to_string(),
                    operational_state: "routable".to_string(),
                    carrier_state: "carrier".to_string(),
                    online_state: "online".to_string(),
                    administrative_state: "configured".to_string(),
                    online: true,
                }],
            },
            ..Default::default()
        };
        assert_eq!(glyph(&state, true), Glyph::Wired);
        assert_eq!(icon_name(&state, true), "nettray-wired");
        assert_eq!(overlay_glyph(&state), Some(Glyph::Airplane));
    }

    #[test]
    fn wifi_states_show_a_wireless_icon() {
        let mut state = NettrayState::default();
        assert_eq!(icon_name(&state, true), "nettray-offline");

        state.wifi = WifiState::Scanning;
        assert_eq!(icon_name(&state, true), "nettray-wireless");

        state.wifi = WifiState::Connected {
            ssid: "test".to_string(),
            portal: PortalState::None,
            signal: 90,
        };
        assert_eq!(icon_name(&state, true), "nettray-wireless");
    }

    #[test]
    fn wired_online_beats_an_offline_icon() {
        let mut state = NettrayState::default();
        state.wired.interfaces.push(WiredInterface {
            index: 2,
            name: "eth0".to_string(),
            operational_state: "routable".to_string(),
            carrier_state: "carrier".to_string(),
            online_state: "online".to_string(),
            administrative_state: "configured".to_string(),
            online: true,
        });
        assert_eq!(icon_name(&state, true), "nettray-wired");
        assert!(wired_online(&state.wired));
    }

    #[test]
    fn a_disconnected_daemon_shows_the_offline_icon() {
        let state = NettrayState::default();
        assert_eq!(icon_name(&state, false), "nettray-offline");
    }

    #[test]
    fn status_labels_describe_the_wifi_state() {
        assert_eq!(
            wifi_status_label(&WifiState::Disconnected, true),
            "Wi-Fi: disconnected"
        );
        assert_eq!(
            wifi_status_label(&WifiState::Scanning, true),
            "Wi-Fi: scanning…"
        );
        assert_eq!(
            wifi_status_label(&WifiState::Connecting, true),
            "Wi-Fi: connecting…"
        );

        let connected = WifiState::Connected {
            ssid: "home".to_string(),
            portal: PortalState::None,
            signal: 90,
        };
        assert_eq!(
            wifi_status_label(&connected, true),
            "Wi-Fi: connected to home ▂▄▆█ (90%)"
        );
    }

    #[test]
    fn a_powered_off_radio_overshadows_the_wifi_state() {
        let connected = WifiState::Connected {
            ssid: "home".to_string(),
            portal: PortalState::None,
            signal: 90,
        };
        assert_eq!(
            wifi_status_label(&connected, false),
            "Wi-Fi: radio off",
            "state cannot be connected while the radio is off"
        );
        assert_eq!(
            wifi_status_label(&WifiState::Disconnected, false),
            "Wi-Fi: radio off"
        );
    }

    #[test]
    fn lever_labels_show_the_switch_position() {
        assert_eq!(lever_label("Wired", true), "Wired: On  ──●");
        assert_eq!(lever_label("Wired", false), "Wired: Off ○──");
        assert_eq!(lever_label("Wi-Fi", true), "Wi-Fi: On  ──●");
        assert_eq!(
            lever_label("Airplane mode", false),
            "Airplane mode: Off ○──"
        );
    }

    #[test]
    fn network_labels_show_connected_check_and_bars() {
        assert_eq!(network_label(&network("home", 90, false)), "▂▄▆█ home");
        assert_eq!(network_label(&network("home", 90, true)), "✓ ▂▄▆█ home");
        assert_eq!(network_label(&network("weak", 5, false)), "weak");
    }

    #[test]
    fn networks_sort_strongest_signal_first() {
        let sorted = sorted_networks(&[
            network("weak", 20, false),
            network("best", 90, false),
            network("mid", 50, false),
        ]);
        let ssids: Vec<&str> = sorted.iter().map(|n| n.ssid.as_str()).collect();
        assert_eq!(ssids, ["best", "mid", "weak"]);
    }
}
