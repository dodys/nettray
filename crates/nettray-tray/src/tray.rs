// SPDX-License-Identifier: MIT
use ksni::menu::{MenuItem, StandardItem, SubMenu};
use ksni::{Category, Icon, OfflineReason, Status, ToolTip, Tray};
use nettray_core::state::StateSnapshot;
use nettray_core::types::{
    AirplaneModeState, NettrayState, VpnKind, VpnState, WifiNetwork, WifiState,
};
use tokio::sync::mpsc::UnboundedSender;

use crate::icons;
use crate::view;

/// User actions requested from the menu, handed to the background worker.
#[derive(Debug, Clone)]
pub enum Action {
    ToggleAirplane,
    Scan,
    Connect(String),
    Disconnect,
    OpenPortal(String),
    Wired {
        interfaces: Vec<String>,
        enabled: bool,
    },
    VpnToggle {
        profile: String,
        kind: VpnKind,
        up: bool,
    },
    Quit,
}

/// The state rendered by the ksni tray.
///
/// `daemon_connected` and `snapshot` are only mutated through
/// `ksni::Handle::update` from the subscription and updater tasks; menu
/// callbacks forward actions over the unbounded channel without blocking.
pub struct TrayState {
    pub snapshot: Option<StateSnapshot>,
    pub daemon_connected: bool,
    pub actions: UnboundedSender<Action>,
}

impl TrayState {
    fn state(&self) -> NettrayState {
        self.snapshot
            .as_ref()
            .map(|snapshot| snapshot.state.clone())
            .unwrap_or_default()
    }

    fn action_item(&self, label: &str, enabled: bool, action: Action) -> MenuItem<Self> {
        let sender = self.actions.clone();
        StandardItem {
            label: label.to_string(),
            enabled,
            activate: Box::new(move |_| {
                let _ = sender.send(action.clone());
            }),
            ..Default::default()
        }
        .into()
    }

    fn network_item(&self, network: &WifiNetwork) -> MenuItem<Self> {
        if network.connected {
            // The connected network is the disconnect control.
            self.action_item(
                &view::network_label(network),
                self.daemon_connected,
                Action::Disconnect,
            )
        } else {
            self.action_item(
                &view::network_label(network),
                !network.connected,
                Action::Connect(network.ssid.clone()),
            )
        }
    }

    /// Non-clickable informational line (e.g. `Wi-Fi: radio off`).
    fn info_item(&self, label: &str) -> MenuItem<Self> {
        StandardItem {
            label: label.to_string(),
            enabled: false,
            ..Default::default()
        }
        .into()
    }

    /// "Wi-Fi networks" is the single Wi-Fi row, and the list itself is the
    /// control: its first item scans, and the connected network item —
    /// marked with `✓` — disconnects when clicked. No lever row: absence of
    /// `✓` means not connected, and a disabled info line explains special
    /// states (radio off).
    fn wifi_submenu(&self) -> MenuItem<Self> {
        let state = self.state();
        let scan_enabled = self.daemon_connected
            && state.wifi_powered
            && !matches!(state.wifi, WifiState::Scanning);

        let mut submenu = vec![self.action_item("Scan for networks…", scan_enabled, Action::Scan)];
        if !state.wifi_powered {
            submenu.push(self.info_item("Wi-Fi: radio off"));
        }
        submenu.extend(
            view::sorted_networks(&state.wifi_networks)
                .iter()
                .map(|n| self.network_item(n)),
        );

        SubMenu {
            label: "Wi-Fi networks".to_string(),
            enabled: self.daemon_connected,
            submenu,
            ..Default::default()
        }
        .into()
    }

    /// One aggregate wired lever: flipping it off turns every online
    /// interface down, flipping it on turns every tracked interface up.
    fn wired_lever(&self) -> MenuItem<Self> {
        let state = self.state();
        let tracked = !state.wired.interfaces.is_empty();
        let online = view::wired_online(&state.wired);
        let sender = self.actions.clone();

        StandardItem {
            label: view::lever_label("Wired", online),
            enabled: tracked && self.daemon_connected,
            activate: Box::new(move |tray: &mut Self| {
                let state = tray.state();
                let any_online = view::wired_online(&state.wired);
                // Disabling targets the online interfaces; enabling targets
                // every tracked interface (none of them are online then).
                let interfaces = state
                    .wired
                    .interfaces
                    .iter()
                    .filter(|interface| !any_online || interface.online)
                    .map(|interface| interface.name.clone())
                    .collect();
                let _ = sender.send(Action::Wired {
                    interfaces,
                    enabled: !any_online,
                });
            }),
            ..Default::default()
        }
        .into()
    }

    /// Opens the sign-in page of the Wi-Fi network's captive portal;
    /// hidden while there is none (see `build_menu` on hiding).
    fn portal_item(&self) -> MenuItem<Self> {
        let state = self.state();
        let url = view::portal_url(&state).filter(|_| self.daemon_connected);
        let mut item = self.action_item(
            "Open portal…",
            url.is_some(),
            Action::OpenPortal(url.unwrap_or_default().to_string()),
        );
        if let MenuItem::Standard(standard) = &mut item {
            standard.visible = url.is_some();
        }
        item
    }

    fn airplane_lever(&self) -> MenuItem<Self> {
        let on = matches!(self.state().airplane, AirplaneModeState::On { .. });
        self.action_item(
            &view::lever_label("Airplane mode", on),
            self.daemon_connected,
            Action::ToggleAirplane,
        )
    }

    /// VPN profile levers: one entry per profile in the config directory,
    /// flipping it up or down.
    fn vpn_submenu(&self) -> MenuItem<Self> {
        let vpns = &self.state().vpns;
        let mut profiles: Vec<&VpnState> = vpns.iter().collect();
        profiles.sort_by_key(|vpn| (vpn.profile(), vpn.kind()));

        let items: Vec<MenuItem<Self>> = profiles
            .into_iter()
            .map(|vpn| {
                self.action_item(
                    &view::lever_label(&view::vpn_name(vpns, vpn), vpn.is_up()),
                    self.daemon_connected,
                    Action::VpnToggle {
                        profile: vpn.profile().to_string(),
                        kind: vpn.kind(),
                        up: !vpn.is_up(),
                    },
                )
            })
            .collect();

        SubMenu {
            label: "VPN".to_string(),
            enabled: self.daemon_connected && !items.is_empty(),
            // Hidden without profiles (see `build_menu` on hiding).
            visible: !items.is_empty(),
            submenu: items,
            ..Default::default()
        }
        .into()
    }

    /// The menu has a fixed structure: the same items always exist in the
    /// same order, only enabled/disabled, visibility and labels change. Some
    /// SNI hosts (ironbar among them) mis-apply structural menu updates, so
    /// nothing is ever added or removed, and no separators are used.
    ///
    /// Two items are hidden rather than disabled when they have nothing to
    /// offer: `Open portal…` without a portal and `VPN` without profiles.
    /// Hosts do not all draw disabled items differently (ironbar with some
    /// styles does not), and hiding is a property change, not a structural
    /// one: ksni sends `ItemsPropertiesUpdated`, and the item keeps its
    /// place. Everything else stays visible and is only disabled, so the
    /// menu does not empty out while the daemon is unreachable.
    fn build_menu(&self) -> Vec<MenuItem<Self>> {
        vec![
            self.wifi_submenu(),
            self.portal_item(),
            self.wired_lever(),
            self.vpn_submenu(),
            self.airplane_lever(),
            self.action_item("Quit", true, Action::Quit),
        ]
    }
}

impl Tray for TrayState {
    fn id(&self) -> String {
        "nettray".to_string()
    }

    fn watcher_online(&self) {
        log::info!("registered with the system tray host");
    }

    /// Keeps running while no tray host is available: at login the bar
    /// often starts after the tray, and a bar can restart. ksni registers
    /// the tray as soon as a host appears.
    fn watcher_offline(&self, reason: OfflineReason) -> bool {
        log::warn!("no system tray host available yet ({reason:?}); waiting for one");
        true
    }

    fn category(&self) -> Category {
        Category::Hardware
    }

    fn title(&self) -> String {
        "Nettray".to_string()
    }

    fn status(&self) -> Status {
        Status::Active
    }

    fn icon_theme_path(&self) -> String {
        icons::icon_theme_path().unwrap_or_default()
    }

    fn icon_name(&self) -> String {
        // An absolute PNG path resolves as a local image on hosts like
        // ironbar; the themed name is the fallback when the theme could
        // not be installed.
        icons::icon_file_path(view::glyph(&self.state(), self.daemon_connected))
            .unwrap_or_else(|| view::icon_name(&self.state(), self.daemon_connected).to_string())
    }

    fn icon_pixmap(&self) -> Vec<Icon> {
        icons::icons(view::glyph(&self.state(), self.daemon_connected))
    }

    fn overlay_icon_name(&self) -> String {
        view::overlay_icon_name(&self.state()).to_string()
    }

    fn overlay_icon_pixmap(&self) -> Vec<Icon> {
        view::overlay_glyph(&self.state())
            .map(icons::icons)
            .unwrap_or_default()
    }

    fn tool_tip(&self) -> ToolTip {
        let state = self.state();
        let airplane = match state.airplane {
            AirplaneModeState::On { .. } => "on",
            AirplaneModeState::Off => "off",
        };
        let vpns: Vec<String> = state
            .vpns
            .iter()
            .filter(|vpn| matches!(vpn, VpnState::Up { .. }))
            .map(|vpn| view::vpn_name(&state.vpns, vpn))
            .collect();
        let vpn = if vpns.is_empty() {
            "off".to_string()
        } else {
            vpns.join(", ")
        };
        ToolTip {
            icon_name: self.icon_name(),
            icon_pixmap: self.icon_pixmap(),
            title: "Nettray".to_string(),
            description: format!(
                "{}\nWired: {}\nVPN: {vpn}\nAirplane mode: {airplane}",
                view::wifi_status_label(&state.wifi, state.wifi_powered),
                if view::wired_online(&state.wired) {
                    "on"
                } else {
                    "off"
                },
            ),
        }
    }

    fn menu_about_to_show(&mut self) {
        log::debug!("tray menu about to show");
    }

    fn menu(&self) -> Vec<MenuItem<Self>> {
        self.build_menu()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use nettray_core::types::{PortalState, WifiSecurity, WiredInterface};

    fn wifi_network(ssid: &str, signal: u8, connected: bool) -> WifiNetwork {
        WifiNetwork {
            path: format!("/net/connman/iwd/phy0/1/{ssid}"),
            ssid: ssid.to_string(),
            security: WifiSecurity::Psk,
            signal,
            known: true,
            connected,
        }
    }

    fn wired_interface(online: bool) -> WiredInterface {
        WiredInterface {
            index: 2,
            name: "eth0".to_string(),
            operational_state: if online { "routable" } else { "off" }.to_string(),
            carrier_state: if online { "carrier" } else { "none" }.to_string(),
            online_state: if online { "online" } else { "" }.to_string(),
            administrative_state: "configured".to_string(),
            online,
        }
    }

    /// Builds a tray plus the receiving end of its action channel.
    fn test_tray(
        networks: Vec<WifiNetwork>,
        wired: Option<bool>,
        connected: bool,
    ) -> (TrayState, tokio::sync::mpsc::UnboundedReceiver<Action>) {
        test_tray_with_power(networks, wired, Vec::new(), true, connected)
    }

    fn test_tray_with_power(
        networks: Vec<WifiNetwork>,
        wired: Option<bool>,
        vpns: Vec<VpnState>,
        powered: bool,
        connected: bool,
    ) -> (TrayState, tokio::sync::mpsc::UnboundedReceiver<Action>) {
        let (sender, receiver) = tokio::sync::mpsc::unbounded_channel();
        let mut state = NettrayState {
            wifi_networks: networks,
            wifi_powered: powered,
            vpns,
            ..Default::default()
        };
        if let Some(online) = wired {
            state.wired.interfaces.push(wired_interface(online));
        }
        (
            TrayState {
                snapshot: Some(StateSnapshot { revision: 1, state }),
                daemon_connected: connected,
                actions: sender,
            },
            receiver,
        )
    }

    fn labels(menu: &[MenuItem<TrayState>]) -> Vec<String> {
        menu.iter()
            .filter_map(|item| match item {
                MenuItem::Standard(item) => Some(item.label.clone()),
                MenuItem::SubMenu(item) => Some(format!("{}submenu", item.label)),
                _ => None,
            })
            .collect()
    }

    fn wifi_submenu(menu: Vec<MenuItem<TrayState>>) -> Vec<MenuItem<TrayState>> {
        menu.into_iter()
            .find_map(|item| match item {
                MenuItem::SubMenu(submenu) if submenu.label == "Wi-Fi networks" => {
                    Some(submenu.submenu)
                }
                _ => None,
            })
            .expect("wifi networks submenu")
    }

    /// Activates every item whose label matches, recursing into submenus.
    fn click(items: Vec<MenuItem<TrayState>>, label: &str, target: &mut TrayState) {
        for item in items {
            match item {
                MenuItem::Standard(item) if item.label == label => (item.activate)(target),
                MenuItem::SubMenu(submenu) => click(submenu.submenu, label, target),
                _ => {}
            }
        }
    }

    #[test]
    fn menu_structure_is_fixed_across_daemon_states() {
        let (connected_tray, _actions) = test_tray(Vec::new(), Some(true), true);
        let (offline_tray, _actions) = test_tray(Vec::new(), None, false);

        let connected = labels(&connected_tray.build_menu());
        let offline = labels(&offline_tray.build_menu());

        assert_eq!(
            connected.len(),
            offline.len(),
            "same items in the same order regardless of state"
        );
        assert_eq!(connected.last(), Some(&"Quit".to_string()));
        assert_eq!(offline.last(), Some(&"Quit".to_string()));
    }

    #[test]
    fn menu_has_no_separators() {
        let (tray, _actions) = test_tray(Vec::new(), Some(true), true);
        assert!(
            !tray
                .build_menu()
                .iter()
                .any(|item| matches!(item, MenuItem::Separator)),
            "separators break some SNI hosts' section handling"
        );
    }

    #[test]
    fn menu_shows_lever_positions() {
        let (tray, _actions) = test_tray(Vec::new(), Some(true), true);
        assert_eq!(
            labels(&tray.build_menu()),
            [
                "Wi-Fi networkssubmenu",
                "Open portal…",
                "Wired: On  ──●",
                "VPNsubmenu",
                "Airplane mode: Off ○──",
                "Quit"
            ]
        );
    }

    #[test]
    fn controls_are_disabled_while_the_daemon_is_unreachable() {
        let (tray, _actions) = test_tray(Vec::new(), Some(false), false);

        let enabled_flags: Vec<bool> = tray
            .build_menu()
            .into_iter()
            .filter_map(|item| match item {
                MenuItem::Standard(item) => Some(item.enabled),
                MenuItem::SubMenu(item) => Some(item.enabled),
                _ => None,
            })
            .collect();

        // Wi-Fi submenu, portal item, Wired lever, VPN submenu, Airplane
        // lever — all disabled (no portal, no VPN profiles); Quit stays
        // enabled.
        assert_eq!(enabled_flags, [false, false, false, false, false, true]);
    }

    #[test]
    fn wifi_submenu_opens_with_a_scan_item() {
        let (tray, _actions) = test_tray(vec![wifi_network("home", 90, false)], None, true);

        let submenu_labels = labels(&wifi_submenu(tray.build_menu()));
        assert_eq!(
            submenu_labels,
            ["Scan for networks…", "▂▄▆█ home"],
            "scan is the first submenu entry"
        );
    }

    #[test]
    fn scan_is_disabled_while_scanning_or_powered_off() {
        let (mut tray, _actions) = test_tray(Vec::new(), None, true);
        tray.snapshot.as_mut().unwrap().state.wifi = WifiState::Scanning;

        let scan_enabled = |tray: &TrayState| {
            wifi_submenu(tray.build_menu())
                .into_iter()
                .find_map(|item| match item {
                    MenuItem::Standard(item) if item.label == "Scan for networks…" => {
                        Some(item.enabled)
                    }
                    _ => None,
                })
                .expect("scan item")
        };
        assert!(!scan_enabled(&tray), "disabled while scanning");

        let (tray, _actions) = test_tray_with_power(Vec::new(), None, Vec::new(), false, true);
        assert!(!scan_enabled(&tray), "disabled while the radio is off");
    }

    #[test]
    fn connected_network_disconnects_when_clicked() {
        let network = wifi_network("home", 90, true);
        let (mut tray, mut actions) = test_tray(vec![network], None, true);
        tray.snapshot.as_mut().unwrap().state.wifi = WifiState::Connected {
            ssid: "home".to_string(),
            portal: PortalState::None,
            signal: 90,
        };

        // The ✓ item is enabled and is the disconnect control.
        let results = wifi_submenu(tray.build_menu())
            .into_iter()
            .filter_map(|item| match item {
                MenuItem::Standard(item) if item.label != "Scan for networks…" => {
                    Some((item.label.clone(), item.enabled))
                }
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(results, vec![("✓ ▂▄▆█ home".to_string(), true)]);

        let mut target = tray.clone_state();
        click(tray.build_menu(), "✓ ▂▄▆█ home", &mut target);
        assert!(matches!(actions.try_recv(), Ok(Action::Disconnect)));
    }

    #[test]
    fn scan_results_are_sorted_strongest_first() {
        let networks = vec![
            wifi_network("weak", 20, false),
            wifi_network("best", 90, false),
        ];
        let (tray, _actions) = test_tray(networks, None, true);

        let submenu_labels = labels(&wifi_submenu(tray.build_menu()));
        assert_eq!(
            submenu_labels,
            ["Scan for networks…", "▂▄▆█ best", "▂ weak"]
        );
    }

    #[test]
    fn radio_off_shows_an_info_line_and_disables_the_scan() {
        let (tray, _actions) = test_tray_with_power(Vec::new(), None, Vec::new(), false, true);

        let submenu_labels = labels(&wifi_submenu(tray.build_menu()));
        assert_eq!(submenu_labels, ["Scan for networks…", "Wi-Fi: radio off"]);

        let scan_enabled = wifi_submenu(tray.build_menu())
            .into_iter()
            .find_map(|item| match item {
                MenuItem::Standard(item) if item.label == "Scan for networks…" => {
                    Some(item.enabled)
                }
                _ => None,
            })
            .expect("scan item");
        let info = wifi_submenu(tray.build_menu())
            .into_iter()
            .find_map(|item| match item {
                MenuItem::Standard(item) if item.label == "Wi-Fi: radio off" => Some(item.enabled),
                _ => None,
            })
            .expect("info item");
        assert!(!scan_enabled, "scan is pointless with the radio off");
        assert!(!info, "the radio-off line is informational only");
    }

    #[test]
    fn clicking_a_network_connects() {
        let (tray, mut actions) = test_tray(vec![wifi_network("home", 90, false)], None, true);
        let mut target = test_tray(vec![wifi_network("home", 90, false)], None, true).0;
        click(tray.build_menu(), "▂▄▆█ home", &mut target);
        assert!(matches!(
            actions.try_recv(),
            Ok(Action::Connect(ssid)) if ssid == "home"
        ));
    }

    #[test]
    fn wired_lever_turns_online_interfaces_off() {
        let (tray, mut actions) = test_tray(Vec::new(), Some(true), true);
        let mut target = test_tray(Vec::new(), Some(true), true).0;
        click(tray.build_menu(), "Wired: On  ──●", &mut target);

        assert!(matches!(
            actions.try_recv(),
            Ok(Action::Wired {
                ref interfaces,
                enabled: false,
            }) if interfaces == &vec!["eth0".to_string()]
        ));
    }

    #[test]
    fn wired_lever_turns_every_tracked_interface_on_when_all_offline() {
        let (tray, mut actions) = test_tray(Vec::new(), Some(false), true);
        let mut target = test_tray(Vec::new(), Some(false), true).0;
        click(tray.build_menu(), "Wired: Off ○──", &mut target);

        assert!(matches!(
            actions.try_recv(),
            Ok(Action::Wired {
                ref interfaces,
                enabled: true,
            }) if interfaces == &vec!["eth0".to_string()]
        ));
    }

    /// The portal item's (enabled, visible) flags.
    fn portal_flags(tray: &TrayState) -> (bool, bool) {
        tray.build_menu()
            .into_iter()
            .find_map(|item| match item {
                MenuItem::Standard(item) if item.label == "Open portal…" => {
                    Some((item.enabled, item.visible))
                }
                _ => None,
            })
            .expect("the portal item is always in the menu")
    }

    #[test]
    fn open_portal_follows_the_captive_portal() {
        let (mut tray, mut actions) = test_tray(vec![wifi_network("cafe", 60, true)], None, true);
        tray.snapshot.as_mut().unwrap().state.wifi = WifiState::Connected {
            ssid: "cafe".to_string(),
            portal: PortalState::None,
            signal: 60,
        };
        assert_eq!(
            portal_flags(&tray),
            (false, false),
            "disabled and hidden without a portal"
        );

        tray.snapshot.as_mut().unwrap().state.wifi = WifiState::Connected {
            ssid: "cafe".to_string(),
            portal: PortalState::Captive {
                url: "http://portal.test/login".to_string(),
            },
            signal: 60,
        };
        assert_eq!(portal_flags(&tray), (true, true));
        let mut target = test_tray(Vec::new(), None, true).0;
        click(tray.build_menu(), "Open portal…", &mut target);
        assert!(matches!(
            actions.try_recv(),
            Ok(Action::OpenPortal(ref url)) if url == "http://portal.test/login"
        ));

        tray.daemon_connected = false;
        assert_eq!(
            portal_flags(&tray),
            (false, false),
            "disabled and hidden while the daemon is unreachable"
        );
    }

    #[test]
    fn airplane_lever_is_queued_from_the_menu() {
        let (tray, mut actions) = test_tray(Vec::new(), None, true);
        let mut target = test_tray(Vec::new(), None, true).0;
        click(tray.build_menu(), "Airplane mode: Off ○──", &mut target);
        assert!(matches!(actions.try_recv(), Ok(Action::ToggleAirplane)));
    }

    #[test]
    fn airplane_on_reflects_in_lever_and_overlay_icon() {
        let (mut tray, _actions) = test_tray(Vec::new(), None, true);
        tray.snapshot.as_mut().unwrap().state.airplane = AirplaneModeState::On {
            was_blocked_before: false,
        };

        assert!(labels(&tray.build_menu()).contains(&"Airplane mode: On  ──●".to_string()));
        // The base icon follows connectivity; airplane mode is the overlay.
        assert!(tray.icon_name().ends_with("nettray-offline.png"));
        assert_eq!(tray.overlay_icon_name(), "nettray-airplane");
        assert_pixmaps_equal(
            tray.overlay_icon_pixmap(),
            icons::icons(view::Glyph::Airplane),
        );
        assert_pixmaps_equal(tray.icon_pixmap(), icons::icons(view::Glyph::Offline));
    }

    #[test]
    fn unknown_networks_queue_connect_actions() {
        let network = wifi_network("coffee-shop", 50, false);
        let (tray, mut actions) = test_tray(vec![network], None, true);
        let mut target = test_tray(Vec::new(), None, true).0;
        click(tray.build_menu(), "▂▄ coffee-shop", &mut target);

        assert!(matches!(
            actions.try_recv(),
            Ok(Action::Connect(ssid)) if ssid == "coffee-shop"
        ));
    }

    #[test]
    fn tooltip_reports_radio_off_state() {
        let (tray, _actions) = test_tray_with_power(Vec::new(), None, Vec::new(), false, true);
        let tooltip = tray.tool_tip();
        assert!(tooltip.description.contains("Wi-Fi: radio off"));
    }

    #[test]
    fn a_vpn_that_is_up_shows_in_the_icon_and_tooltip() {
        let vpns = vec![
            VpnState::Up {
                profile: "home".to_string(),
                kind: nettray_core::types::VpnKind::WireGuard,
            },
            VpnState::Down {
                profile: "office".to_string(),
                kind: nettray_core::types::VpnKind::OpenVPN,
            },
        ];
        let (mut tray, _actions) = test_tray(Vec::new(), None, true);
        assert!(tray.tool_tip().description.contains("VPN: off"));

        let state = &mut tray.snapshot.as_mut().unwrap().state;
        state.vpns = vpns;
        state.wifi = WifiState::Connected {
            ssid: "home".to_string(),
            portal: PortalState::None,
            signal: 90,
        };
        assert!(tray.tool_tip().description.contains("VPN: home\n"));
        assert!(tray.icon_name().ends_with("nettray-wireless-4-vpn.png"));
        let glyph = view::Glyph::Wireless {
            level: 4,
            vpn: true,
        };
        assert_pixmaps_equal(tray.icon_pixmap(), icons::icons(glyph));
    }

    #[test]
    fn disconnected_daemon_icon_and_pixmap_are_offline() {
        let (tray, _actions) = test_tray(Vec::new(), None, false);
        // The icon name is an absolute PNG path from the embedded theme.
        assert!(tray.icon_name().ends_with("nettray-offline.png"));
        assert_pixmaps_equal(tray.icon_pixmap(), icons::icons(view::Glyph::Offline));
    }

    #[test]
    fn vpn_submenu_lists_profiles_with_lever_positions() {
        let vpns = vec![
            VpnState::Down {
                profile: "office".to_string(),
                kind: nettray_core::types::VpnKind::OpenVPN,
            },
            VpnState::Up {
                profile: "home".to_string(),
                kind: nettray_core::types::VpnKind::WireGuard,
            },
        ];
        let (tray, _actions) = test_tray_with_power(Vec::new(), None, vpns, true, true);

        let vpn_labels = labels(&vpn_submenu(tray.build_menu()));
        assert_eq!(vpn_labels, ["home: On  ──●", "office: Off ○──"]);
        assert!(
            tray.build_menu().into_iter().any(|item| matches!(
                item,
                MenuItem::SubMenu(submenu)
                    if submenu.label == "VPN" && submenu.visible && submenu.enabled
            )),
            "with profiles the submenu is shown and enabled"
        );
    }

    #[test]
    fn vpn_levers_queue_toggle_actions() {
        let vpns = vec![
            VpnState::Down {
                profile: "office".to_string(),
                kind: nettray_core::types::VpnKind::OpenVPN,
            },
            VpnState::Up {
                profile: "home".to_string(),
                kind: nettray_core::types::VpnKind::WireGuard,
            },
        ];
        let (tray, mut actions) = test_tray_with_power(Vec::new(), None, vpns, true, true);
        let mut target = test_tray_with_power(
            Vec::new(),
            None,
            vec![
                VpnState::Down {
                    profile: "office".to_string(),
                    kind: nettray_core::types::VpnKind::OpenVPN,
                },
                VpnState::Up {
                    profile: "home".to_string(),
                    kind: nettray_core::types::VpnKind::WireGuard,
                },
            ],
            true,
            true,
        )
        .0;
        click(tray.build_menu(), "home: On  ──●", &mut target);
        click(tray.build_menu(), "office: Off ○──", &mut target);

        assert!(matches!(
            actions.try_recv(),
            Ok(Action::VpnToggle { ref profile, kind: VpnKind::WireGuard, up: false })
                if profile == "home"
        ));
        assert!(matches!(
            actions.try_recv(),
            Ok(Action::VpnToggle { ref profile, kind: VpnKind::OpenVPN, up: true })
                if profile == "office"
        ));
    }

    #[test]
    fn a_shared_vpn_name_gets_one_lever_per_kind() {
        let vpns = vec![
            VpnState::Down {
                profile: "office".to_string(),
                kind: VpnKind::OpenVPN,
            },
            VpnState::Up {
                profile: "office".to_string(),
                kind: VpnKind::WireGuard,
            },
        ];
        let (tray, mut actions) = test_tray_with_power(Vec::new(), None, vpns.clone(), true, true);
        let mut target = test_tray_with_power(Vec::new(), None, vpns, true, true).0;

        let vpn_labels = labels(&vpn_submenu(tray.build_menu()));
        assert_eq!(
            vpn_labels,
            ["office (WireGuard): On  ──●", "office (OpenVPN): Off ○──"]
        );

        click(tray.build_menu(), "office (OpenVPN): Off ○──", &mut target);
        assert!(matches!(
            actions.try_recv(),
            Ok(Action::VpnToggle { ref profile, kind: VpnKind::OpenVPN, up: true })
                if profile == "office"
        ));
    }

    #[test]
    fn vpn_submenu_is_hidden_when_there_are_no_profiles() {
        let (tray, _actions) = test_tray(Vec::new(), None, true);
        let submenu = tray
            .build_menu()
            .into_iter()
            .find_map(|item| match item {
                MenuItem::SubMenu(submenu) if submenu.label == "VPN" => Some(submenu),
                _ => None,
            })
            .expect("vpn submenu is always present for a stable structure");
        assert!(!submenu.enabled, "no profiles: nothing to toggle");
        assert!(!submenu.visible, "no profiles: nothing to show");
        assert!(submenu.submenu.is_empty());
    }

    fn vpn_submenu(menu: Vec<MenuItem<TrayState>>) -> Vec<MenuItem<TrayState>> {
        menu.into_iter()
            .find_map(|item| match item {
                MenuItem::SubMenu(submenu) if submenu.label == "VPN" => Some(submenu.submenu),
                _ => None,
            })
            .expect("vpn networks submenu")
    }

    #[test]
    fn icon_names_point_at_installed_theme_pngs() {
        for glyph in view::Glyph::ALL {
            let name = glyph.icon_name();
            let path = icons::icon_file_path(glyph).expect("embedded theme installed");
            assert!(
                path.ends_with(&format!("32x32/apps/{name}.png")),
                "unexpected icon path: {path}"
            );
            assert!(
                std::path::Path::new(&path).is_file(),
                "icon file missing: {path}"
            );
        }
    }

    impl TrayState {
        /// A mutable stand-in for menu activation callbacks in tests.
        fn clone_state(&self) -> TrayState {
            TrayState {
                snapshot: self.snapshot.clone(),
                daemon_connected: self.daemon_connected,
                actions: self.actions.clone(),
            }
        }
    }

    fn assert_pixmaps_equal(actual: Vec<Icon>, expected: Vec<Icon>) {
        assert_eq!(actual.len(), expected.len());
        for (actual, expected) in actual.iter().zip(&expected) {
            assert_eq!(actual.width, expected.width);
            assert_eq!(actual.height, expected.height);
            assert_eq!(actual.data, expected.data);
        }
    }
}
