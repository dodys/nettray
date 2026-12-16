// SPDX-License-Identifier: MIT
use nettray_core::types::{
    AirplaneModeState, KnownWifiNetwork, KnownWifiSecurity, NettrayState, PortalState, VpnKind,
    VpnState, WifiNetwork, WifiSecurity, WifiState, WiredInterface, WiredState,
};
use nettray_core::view::{
    Glyph, glyph, icon_name, known_security_label, lever_label, network_label, overlay_glyph,
    overlay_icon_name, portal_url, security_label, signal_bars, sorted_known_networks,
    sorted_networks, vpn_name, wifi_status_label, wired_online,
};

fn network(ssid: &str, signal: u8, connected: bool) -> WifiNetwork {
    WifiNetwork {
        path: format!("/net/connman/iwd/0/3/{ssid}"),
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

    assert_eq!(
        glyph(&state, true),
        Glyph::Wireless {
            level: 4,
            vpn: false
        }
    );
    assert_eq!(icon_name(&state, true), "nettray-wireless-4");
    assert_eq!(overlay_glyph(&state), Some(Glyph::Airplane));
    assert_eq!(overlay_icon_name(&state), "nettray-airplane");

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
    assert_eq!(glyph(&state, true), Glyph::Wired { vpn: false });
    assert_eq!(icon_name(&state, true), "nettray-wired");
    assert_eq!(overlay_glyph(&state), Some(Glyph::Airplane));
}

#[test]
fn wired_online_beats_every_wifi_state() {
    // The wired link is the active path even while the radio scans,
    // connects, or is connected (prefer_wired disabled).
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

    state.wifi = WifiState::Scanning;
    assert_eq!(icon_name(&state, true), "nettray-wired");

    state.wifi = WifiState::Connecting;
    assert_eq!(icon_name(&state, true), "nettray-wired");

    state.wifi = WifiState::Connected {
        ssid: "home".to_string(),
        portal: PortalState::None,
        signal: 90,
    };
    assert_eq!(icon_name(&state, true), "nettray-wired");
    assert!(wired_online(&state.wired));

    // With the wired link gone, the same Wi-Fi states show wireless.
    state.wired.interfaces.clear();
    assert_eq!(icon_name(&state, true), "nettray-wireless-4");
}

#[test]
fn the_wifi_icon_follows_the_signal_bars() {
    for (signal, name) in [
        (0, "nettray-wireless-1"),
        (30, "nettray-wireless-1"),
        (31, "nettray-wireless-2"),
        (56, "nettray-wireless-3"),
        (81, "nettray-wireless-4"),
    ] {
        let state = NettrayState {
            wifi: WifiState::Connected {
                ssid: "home".to_string(),
                portal: PortalState::None,
                signal,
            },
            ..Default::default()
        };
        assert_eq!(icon_name(&state, true), name, "signal {signal}");
    }
}

#[test]
fn a_scan_keeps_the_level_of_the_connected_network() {
    // iwd reports a connected station that scans as Scanning.
    let mut state = NettrayState {
        wifi: WifiState::Scanning,
        wifi_networks: vec![network("other", 90, false), network("home", 40, true)],
        ..Default::default()
    };
    assert_eq!(icon_name(&state, true), "nettray-wireless-2");

    // Without a connected network the full fan shows radio activity.
    state.wifi_networks.clear();
    assert_eq!(icon_name(&state, true), "nettray-wireless-4");
    state.wifi = WifiState::Connecting;
    assert_eq!(icon_name(&state, true), "nettray-wireless-4");
}

#[test]
fn a_vpn_that_is_up_adds_the_lock() {
    let mut state = NettrayState {
        wifi: WifiState::Connected {
            ssid: "home".to_string(),
            portal: PortalState::None,
            signal: 60,
        },
        vpns: vec![VpnState::Down {
            profile: "office".to_string(),
            kind: VpnKind::WireGuard,
        }],
        ..Default::default()
    };
    assert_eq!(icon_name(&state, true), "nettray-wireless-3");

    state.vpns.push(VpnState::Up {
        profile: "home".to_string(),
        kind: VpnKind::OpenVPN,
    });
    assert_eq!(
        glyph(&state, true),
        Glyph::Wireless {
            level: 3,
            vpn: true
        }
    );
    assert_eq!(icon_name(&state, true), "nettray-wireless-3-vpn");

    state.wired.interfaces.push(WiredInterface {
        index: 2,
        name: "eth0".to_string(),
        operational_state: "routable".to_string(),
        carrier_state: "carrier".to_string(),
        online_state: "online".to_string(),
        administrative_state: "configured".to_string(),
        online: true,
    });
    assert_eq!(icon_name(&state, true), "nettray-wired-vpn");

    // Offline has no lock: nothing goes through the VPN.
    state.wired.interfaces.clear();
    state.wifi = WifiState::Disconnected;
    assert_eq!(icon_name(&state, true), "nettray-offline");
}

#[test]
fn a_captive_portal_shows_in_the_label_and_gives_its_url() {
    let mut state = NettrayState {
        wifi: WifiState::Connected {
            ssid: "cafe".to_string(),
            portal: PortalState::None,
            signal: 60,
        },
        ..Default::default()
    };
    assert_eq!(portal_url(&state), None);
    assert!(!wifi_status_label(&state.wifi, true).contains("sign-in"));

    state.wifi = WifiState::Connected {
        ssid: "cafe".to_string(),
        portal: PortalState::Captive {
            url: "http://portal.cafe.test/login".to_string(),
        },
        signal: 60,
    };
    assert_eq!(portal_url(&state), Some("http://portal.cafe.test/login"));
    assert_eq!(
        wifi_status_label(&state.wifi, true),
        "Wi-Fi: connected to cafe ▂▄▆ (60%), sign-in required"
    );

    state.wifi = WifiState::Disconnected;
    assert_eq!(portal_url(&state), None);
}

#[test]
fn every_glyph_has_its_own_icon_name() {
    let mut names: Vec<_> = Glyph::ALL.iter().map(|glyph| glyph.icon_name()).collect();
    names.sort_unstable();
    names.dedup();
    assert_eq!(names.len(), Glyph::ALL.len());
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
    assert_eq!(wifi_status_label(&connected, false), "Wi-Fi: radio off");
}

#[test]
fn lever_labels_show_the_switch_position() {
    assert_eq!(lever_label("Wired", true), "Wired: On  ──●");
    assert_eq!(lever_label("Wired", false), "Wired: Off ○──");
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

#[test]
fn security_labels_are_lowercase() {
    assert_eq!(security_label(&WifiSecurity::Open), "open");
    assert_eq!(security_label(&WifiSecurity::Wpa8021x), "8021x");
}

#[test]
fn vpn_names_show_the_kind_only_when_a_name_is_shared() {
    let down = |profile: &str, kind| VpnState::Down {
        profile: profile.to_string(),
        kind,
    };
    let vpns = [
        down("office", VpnKind::WireGuard),
        down("office", VpnKind::OpenVPN),
        down("home", VpnKind::WireGuard),
    ];
    assert_eq!(vpn_name(&vpns, &vpns[0]), "office (WireGuard)");
    assert_eq!(vpn_name(&vpns, &vpns[1]), "office (OpenVPN)");
    assert_eq!(vpn_name(&vpns, &vpns[2]), "home");
}

fn known(name: &str, security: KnownWifiSecurity) -> KnownWifiNetwork {
    KnownWifiNetwork {
        name: name.to_string(),
        security,
        hidden: false,
        autoconnect: true,
        last_connected: None,
    }
}

#[test]
fn known_networks_sort_by_name_then_security() {
    let sorted = sorted_known_networks(&[
        known("work", KnownWifiSecurity::Wpa8021x),
        known("guest", KnownWifiSecurity::Psk),
        known("guest", KnownWifiSecurity::Open),
    ]);
    let order: Vec<_> = sorted
        .iter()
        .map(|network| {
            (
                network.name.as_str(),
                known_security_label(network.security),
            )
        })
        .collect();
    assert_eq!(
        order,
        [("guest", "open"), ("guest", "psk"), ("work", "8021x")]
    );
}

#[test]
fn known_networks_serialize_like_scan_results() {
    let mut network = known("cafe", KnownWifiSecurity::Wpa8021x);
    network.last_connected = Some("2026-12-16T10:00:00Z".to_string());
    assert_eq!(
        serde_json::to_value(&network).unwrap(),
        serde_json::json!({
            "name": "cafe",
            "security": "8021x",
            "hidden": false,
            "autoconnect": true,
            "last_connected": "2026-12-16T10:00:00Z",
        })
    );
    assert_eq!(
        serde_json::from_value::<KnownWifiSecurity>(serde_json::json!("Hotspot")).unwrap(),
        KnownWifiSecurity::Hotspot
    );
}
