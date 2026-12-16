// SPDX-License-Identifier: MIT
//! Fake-backend integration tests: real daemon state machine + state hub,
//! driven through fake iwd/wired/VPN/airplane backends.

use std::io;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use nettray_core::ipc::{ErrorCode, Request, Response};
use nettray_core::state::StateSnapshot;
use nettray_core::types::{
    AirplaneModeState, KnownWifiNetwork, KnownWifiSecurity, NettrayState, PortalState, WifiNetwork,
    WifiSecurity, WifiState, WifiStatus, WiredInterface, WiredState,
};
use tokio::sync::{mpsc, watch};

use crate::actions::airplane::AirplaneControl;
use crate::backends::portal::{PortalProbe, ProbeResult};
use crate::backends::vpn::{VpnBackend, VpnCredentials, VpnRegistry};
use crate::backends::wifi_iwd::{WifiBackend, choose_known};
use crate::backends::wired::WiredControl;
use crate::prefer_wired::PreferWired;
use crate::state::{DaemonState, PortalTiming, dispatch};

// ---------------------------------------------------------------- fakes

#[derive(Clone)]
struct FakeWifi {
    inner: Arc<tokio::sync::Mutex<FakeWifiInner>>,
    /// The channel the daemon handed to the backend for refresh events.
    daemon_events: Arc<tokio::sync::Mutex<Option<mpsc::UnboundedSender<()>>>>,
    /// How often the daemon read the Wi-Fi status.
    status_reads: Arc<AtomicUsize>,
}

#[derive(Default)]
struct FakeWifiInner {
    powered: bool,
    networks: Vec<WifiNetwork>,
    connected_ssid: Option<String>,
    /// Saved networks, in or out of range.
    saved: Vec<KnownWifiNetwork>,
}

impl FakeWifi {
    fn new(networks: Vec<WifiNetwork>) -> (Self, Arc<tokio::sync::Mutex<FakeWifiInner>>) {
        let inner = Arc::new(tokio::sync::Mutex::new(FakeWifiInner {
            powered: true,
            networks,
            connected_ssid: None,
            saved: Vec::new(),
        }));
        (
            Self {
                inner: Arc::clone(&inner),
                daemon_events: Arc::new(tokio::sync::Mutex::new(None)),
                status_reads: Arc::new(AtomicUsize::new(0)),
            },
            inner,
        )
    }

    async fn save(&self, name: &str, security: KnownWifiSecurity) {
        self.inner.lock().await.saved.push(KnownWifiNetwork {
            name: name.to_string(),
            security,
            hidden: false,
            autoconnect: true,
            last_connected: None,
        });
    }

    /// Simulates an iwd D-Bus property change for the daemon's monitor.
    fn notify_daemon(&self) {
        let daemon_events = self.daemon_events.clone();
        tokio::spawn(async move {
            if let Some(sender) = daemon_events.lock().await.clone() {
                let _ = sender.send(());
            }
        });
    }

    fn render(&self, inner: &FakeWifiInner) -> WifiStatus {
        WifiStatus {
            state: match &inner.connected_ssid {
                Some(ssid) => WifiState::Connected {
                    ssid: ssid.clone(),
                    portal: PortalState::None,
                    signal: 80,
                },
                None => WifiState::Disconnected,
            },
            networks: inner.networks.clone(),
            powered: inner.powered,
        }
    }
}

#[async_trait]
impl WifiBackend for FakeWifi {
    async fn status(&self) -> io::Result<WifiStatus> {
        self.status_reads.fetch_add(1, Ordering::SeqCst);
        Ok(self.render(&*self.inner.lock().await))
    }

    async fn scan(&self) -> io::Result<WifiStatus> {
        self.status().await
    }

    async fn connect(&self, ssid: &str, passphrase: Option<&str>) -> io::Result<WifiStatus> {
        let mut inner = self.inner.lock().await;
        let network = inner
            .networks
            .iter()
            .find(|network| network.ssid == ssid)
            .ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::NotFound,
                    format!("network {ssid} is not in the scan results"),
                )
            })?
            .clone();

        match network.security {
            WifiSecurity::Open => {}
            WifiSecurity::Psk => {
                if passphrase.is_none() && !network.known {
                    return Err(io::Error::new(
                        io::ErrorKind::PermissionDenied,
                        "passphrase required",
                    ));
                }
            }
            WifiSecurity::Wep | WifiSecurity::Wpa8021x => {
                return Err(io::Error::new(
                    io::ErrorKind::Unsupported,
                    format!("unsupported security: {:?}", network.security),
                ));
            }
        }

        inner.connected_ssid = Some(ssid.to_string());
        Ok(self.render(&inner))
    }

    async fn disconnect(&self) -> io::Result<WifiStatus> {
        self.inner.lock().await.connected_ssid = None;
        self.status().await
    }

    async fn set_powered(&self, enabled: bool) -> io::Result<WifiStatus> {
        let mut inner = self.inner.lock().await;
        inner.powered = enabled;
        if !enabled {
            inner.connected_ssid = None;
        }
        Ok(self.render(&inner))
    }

    async fn autoconnect(&self) -> io::Result<WifiStatus> {
        let mut inner = self.inner.lock().await;
        let target = inner
            .networks
            .iter()
            .filter(|network| network.known && Some(&network.ssid) != inner.connected_ssid.as_ref())
            .max_by_key(|network| network.signal)
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "no known networks in range"))?
            .clone();
        inner.connected_ssid = Some(target.ssid);
        Ok(self.render(&inner))
    }

    async fn known_networks(&self) -> io::Result<Vec<KnownWifiNetwork>> {
        Ok(self.inner.lock().await.saved.clone())
    }

    /// Like iwd: the saved entry goes, and a connected network with that
    /// name is disconnected.
    async fn forget(
        &self,
        name: &str,
        security: Option<KnownWifiSecurity>,
    ) -> io::Result<WifiStatus> {
        let mut inner = self.inner.lock().await;
        let entries: Vec<(usize, KnownWifiNetwork)> =
            inner.saved.iter().cloned().enumerate().collect();
        let index = *choose_known(&entries, name, security)?;
        inner.saved.remove(index);
        if !inner.saved.iter().any(|network| network.name == name) {
            for network in inner
                .networks
                .iter_mut()
                .filter(|network| network.ssid == name)
            {
                network.known = false;
            }
        }
        if inner.connected_ssid.as_deref() == Some(name) {
            inner.connected_ssid = None;
        }
        Ok(self.render(&inner))
    }

    async fn spawn_property_monitor(&self, events: mpsc::UnboundedSender<()>) -> io::Result<()> {
        *self.daemon_events.lock().await = Some(events);
        Ok(())
    }
}

#[derive(Clone)]
struct FakeWired {
    inner: Arc<tokio::sync::Mutex<WiredState>>,
    daemon_events: Arc<tokio::sync::Mutex<Option<mpsc::UnboundedSender<()>>>>,
    /// Makes every state read fail, like an unreachable networkd.
    failing: Arc<AtomicBool>,
}

impl FakeWired {
    fn new() -> (Self, Arc<tokio::sync::Mutex<WiredState>>) {
        let inner = Arc::new(tokio::sync::Mutex::new(WiredState::default()));
        (
            Self {
                inner: Arc::clone(&inner),
                daemon_events: Arc::new(tokio::sync::Mutex::new(None)),
                failing: Arc::new(AtomicBool::new(false)),
            },
            inner,
        )
    }

    fn notify_daemon(&self) {
        let daemon_events = self.daemon_events.clone();
        tokio::spawn(async move {
            if let Some(sender) = daemon_events.lock().await.clone() {
                let _ = sender.send(());
            }
        });
    }
}

#[async_trait]
impl WiredControl for FakeWired {
    async fn get_state(&self) -> io::Result<WiredState> {
        if self.failing.load(Ordering::SeqCst) {
            return Err(io::Error::other("networkd is not running"));
        }
        Ok(self.inner.lock().await.clone())
    }

    async fn toggle_interface(&self, name: &str, enabled: bool) -> io::Result<()> {
        let mut inner = self.inner.lock().await;
        for interface in &mut inner.interfaces {
            if interface.name == name {
                interface.online = enabled;
            }
        }
        Ok(())
    }

    async fn spawn_property_monitor(&self, events: mpsc::UnboundedSender<()>) -> io::Result<()> {
        *self.daemon_events.lock().await = Some(events);
        Ok(())
    }
}

#[derive(Clone)]
struct FakeVpn {
    up: Arc<AtomicBool>,
    daemon_events: Arc<tokio::sync::Mutex<Option<mpsc::UnboundedSender<()>>>>,
    /// `vpn.up` waits for this lock, so a test can hold it to simulate a
    /// slow handshake.
    handshake: Arc<tokio::sync::Mutex<()>>,
}

impl FakeVpn {
    fn new() -> Self {
        Self {
            up: Arc::new(AtomicBool::new(false)),
            daemon_events: Arc::new(tokio::sync::Mutex::new(None)),
            handshake: Arc::new(tokio::sync::Mutex::new(())),
        }
    }

    fn notify_daemon(&self) {
        let daemon_events = self.daemon_events.clone();
        tokio::spawn(async move {
            if let Some(sender) = daemon_events.lock().await.clone() {
                let _ = sender.send(());
            }
        });
    }

    fn set_up(&self, up: bool) {
        self.up.store(up, Ordering::SeqCst);
        self.notify_daemon();
    }
}

#[async_trait]
impl VpnBackend for FakeVpn {
    fn kind(&self) -> nettray_core::types::VpnKind {
        nettray_core::types::VpnKind::WireGuard
    }

    async fn profiles(&self) -> io::Result<Vec<String>> {
        Ok(vec!["office".to_string()])
    }

    async fn status(&self) -> io::Result<Vec<nettray_core::types::VpnState>> {
        let up = self.up.load(Ordering::SeqCst);
        Ok(vec![if up {
            nettray_core::types::VpnState::Up {
                profile: "office".to_string(),
                kind: nettray_core::types::VpnKind::WireGuard,
            }
        } else {
            nettray_core::types::VpnState::Down {
                profile: "office".to_string(),
                kind: nettray_core::types::VpnKind::WireGuard,
            }
        }])
    }

    async fn up(
        &self,
        _profile: &str,
        _credentials: Option<&VpnCredentials>,
    ) -> io::Result<nettray_core::types::VpnState> {
        drop(self.handshake.lock().await);
        self.set_up(true);
        self.status()
            .await?
            .into_iter()
            .next()
            .ok_or_else(|| io::Error::other("fake vpn status empty"))
    }

    async fn down(&self, _profile: &str) -> io::Result<nettray_core::types::VpnState> {
        self.set_up(false);
        self.status()
            .await?
            .into_iter()
            .next()
            .ok_or_else(|| io::Error::other("fake vpn status empty"))
    }

    async fn spawn_state_monitor(&self, events: mpsc::UnboundedSender<()>) -> io::Result<()> {
        *self.daemon_events.lock().await = Some(events);
        Ok(())
    }
}

struct FakeAirplane {
    inner: Arc<std::sync::Mutex<AirplaneModeState>>,
}

impl FakeAirplane {
    fn new() -> (Self, Arc<std::sync::Mutex<AirplaneModeState>>) {
        let inner = Arc::new(std::sync::Mutex::new(AirplaneModeState::Off));
        (
            Self {
                inner: Arc::clone(&inner),
            },
            inner,
        )
    }
}

impl AirplaneControl for FakeAirplane {
    fn status(&self) -> io::Result<AirplaneModeState> {
        Ok(self.inner.lock().unwrap().clone())
    }

    fn on(&self) -> io::Result<()> {
        *self.inner.lock().unwrap() = AirplaneModeState::On {
            was_blocked_before: false,
        };
        Ok(())
    }

    fn off(&self) -> io::Result<()> {
        *self.inner.lock().unwrap() = AirplaneModeState::Off;
        Ok(())
    }

    fn toggle(&self) -> io::Result<()> {
        let mut inner = self.inner.lock().unwrap();
        *inner = match *inner {
            AirplaneModeState::Off => AirplaneModeState::On {
                was_blocked_before: false,
            },
            AirplaneModeState::On { .. } => AirplaneModeState::Off,
        };
        Ok(())
    }
}

/// A portal check that answers what the test sets.
#[derive(Clone)]
struct FakePortal {
    answer: Arc<std::sync::Mutex<ProbeResult>>,
    checks: Arc<AtomicUsize>,
}

impl FakePortal {
    fn new(answer: ProbeResult) -> Self {
        Self {
            answer: Arc::new(std::sync::Mutex::new(answer)),
            checks: Arc::new(AtomicUsize::new(0)),
        }
    }

    fn answer(&self, answer: ProbeResult) {
        *self.answer.lock().unwrap() = answer;
    }
}

#[async_trait]
impl PortalProbe for FakePortal {
    async fn check(&self) -> ProbeResult {
        self.checks.fetch_add(1, Ordering::SeqCst);
        self.answer.lock().unwrap().clone()
    }

    async fn spawn_change_monitor(&self, _events: mpsc::UnboundedSender<()>) -> io::Result<()> {
        Ok(())
    }
}

// ------------------------------------------------------------- harness

struct Harness {
    state: Arc<DaemonState>,
    wifi: FakeWifi,
    wired: FakeWired,
    vpn: FakeVpn,
    wired_inner: Arc<tokio::sync::Mutex<WiredState>>,
    receiver: watch::Receiver<StateSnapshot>,
}

async fn wait_for(
    receiver: &mut watch::Receiver<StateSnapshot>,
    description: &str,
    predicate: impl Fn(&NettrayState) -> bool,
) -> StateSnapshot {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    loop {
        let snapshot = receiver.borrow_and_update().clone();
        if predicate(&snapshot.state) {
            return snapshot;
        }
        if tokio::time::Instant::now() >= deadline {
            panic!("timed out waiting for {description}");
        }
        receiver
            .changed()
            .await
            .expect("daemon state hub remains alive");
    }
}

fn routable_eth0() -> WiredState {
    WiredState {
        interfaces: vec![WiredInterface {
            index: 2,
            name: "eth0".to_string(),
            operational_state: "routable".to_string(),
            carrier_state: "carrier".to_string(),
            online_state: "online".to_string(),
            administrative_state: "configured".to_string(),
            online: true,
        }],
    }
}

fn home_network(known: bool, connected: bool) -> WifiNetwork {
    WifiNetwork {
        path: "/net/connman/iwd/0/3/home".to_string(),
        ssid: "home".to_string(),
        security: WifiSecurity::Psk,
        signal: 90,
        known,
        connected,
    }
}

fn cafe_network() -> WifiNetwork {
    WifiNetwork {
        path: "/net/connman/iwd/0/3/cafe".to_string(),
        ssid: "cafe".to_string(),
        security: WifiSecurity::Psk,
        signal: 60,
        known: false,
        connected: false,
    }
}

fn guest_network(known: bool, connected: bool) -> WifiNetwork {
    WifiNetwork {
        path: "/net/connman/iwd/0/3/guest".to_string(),
        ssid: "guest".to_string(),
        security: WifiSecurity::Open,
        signal: 40,
        known,
        connected,
    }
}

async fn harness(networks: Vec<WifiNetwork>, prefer_wired: bool) -> Harness {
    harness_with_portal(networks, prefer_wired, None).await
}

async fn harness_with_portal(
    networks: Vec<WifiNetwork>,
    prefer_wired: bool,
    portal: Option<FakePortal>,
) -> Harness {
    let (fake_wifi, _wifi_inner) = FakeWifi::new(networks);
    let (fake_wired, wired_inner) = FakeWired::new();
    let (fake_airplane, _airplane_inner) = FakeAirplane::new();
    let fake_vpn = FakeVpn::new();

    let daemon = DaemonState::with_backends(
        Box::new(fake_wifi.clone()),
        Box::new(fake_wired.clone()),
        VpnRegistry::new(vec![Box::new(fake_vpn.clone())]),
        Box::new(fake_airplane),
        PreferWired::with_debounce(prefer_wired, Duration::from_millis(20)),
        portal.map(|portal| Box::new(portal) as Box<dyn PortalProbe>),
    );
    let receiver = daemon.subscribe();

    let state = Arc::new(daemon);
    DaemonState::spawn_wifi_monitor(&state)
        .await
        .expect("wifi monitor");
    DaemonState::spawn_wired_monitor(&state)
        .await
        .expect("wired monitor");
    DaemonState::spawn_vpn_monitor(&state)
        .await
        .expect("vpn monitor");
    DaemonState::spawn_portal_monitor(
        &state,
        PortalTiming {
            settle: Duration::from_millis(5),
            recheck: Duration::from_millis(20),
            retry: Duration::from_millis(5),
            retry_max: Duration::from_millis(20),
        },
    )
    .await
    .expect("portal monitor");

    Harness {
        state,
        wifi: fake_wifi,
        wired: fake_wired,
        vpn: fake_vpn,
        wired_inner,
        receiver,
    }
}

async fn request(harness: &Harness, method: &str, params: serde_json::Value) -> Response {
    dispatch(Arc::clone(&harness.state), Request::new(method, params)).await
}

// -------------------------------------------------------------- tests

/// Fake iwd → state machine → assert the state
/// sequence, including the autoconnect transition.
#[tokio::test]
async fn wifi_state_sequence_through_fake_iwd() {
    let harness = harness(
        vec![
            home_network(true, false),
            cafe_network(),
            guest_network(false, false),
        ],
        false,
    )
    .await;
    let mut receiver = harness.receiver.clone();

    // Unknown PSK without a passphrase → credential_required, no change.
    let response = request(
        &harness,
        "wifi.connect",
        serde_json::json!({"ssid": "cafe"}),
    )
    .await;
    let error = response.error.expect("credential_required error");
    assert_eq!(error.code, ErrorCode::CredentialRequired);
    assert!(matches!(
        receiver.borrow_and_update().state.wifi,
        WifiState::Disconnected
    ));

    // Explicit connect → connected, published through the hub.
    let response = request(
        &harness,
        "wifi.connect",
        serde_json::json!({"ssid": "home", "passphrase": "secret"}),
    )
    .await;
    assert!(response.error.is_none(), "connect must succeed");
    let snapshot = wait_for(&mut receiver, "wifi connected", |state| {
        matches!(state.wifi, WifiState::Connected { .. })
    })
    .await;
    assert!(matches!(
        snapshot.state.wifi,
        WifiState::Connected { ref ssid, .. } if ssid == "home"
    ));

    // Autoconnect picks the strongest known network after a manual drop.
    let response = request(&harness, "wifi.disconnect", serde_json::Value::Null).await;
    assert!(response.error.is_none());
    wait_for(&mut receiver, "wifi disconnected", |state| {
        matches!(state.wifi, WifiState::Disconnected)
    })
    .await;
    let response = request(&harness, "wifi.autoconnect", serde_json::Value::Null).await;
    assert!(response.error.is_none(), "autoconnect must find a network");
    let snapshot = wait_for(&mut receiver, "wifi connected again", |state| {
        matches!(state.wifi, WifiState::Connected { .. })
    })
    .await;
    assert!(matches!(
        snapshot.state.wifi,
        WifiState::Connected { ref ssid, .. } if ssid == "home"
    ));

    // Guest (open, unknown) connect succeeds without credentials.
    let response = request(
        &harness,
        "wifi.connect",
        serde_json::json!({"ssid": "guest"}),
    )
    .await;
    assert!(response.error.is_none(), "open networks need no passphrase");
    wait_for(
        &mut receiver,
        "connected to guest",
        |state| matches!(state.wifi, WifiState::Connected { ref ssid, .. } if ssid == "guest"),
    )
    .await;
}

/// Wired routable while wifi connected → wifi disconnects once the debounce
/// runs out, without any further backend event, and the policy does not
/// fight a manual reconnect.
#[tokio::test]
async fn prefer_wired_disconnects_after_the_debounce() {
    let harness = harness(vec![home_network(true, false)], true).await;
    let mut receiver = harness.receiver.clone();

    request(
        &harness,
        "wifi.connect",
        serde_json::json!({"ssid": "home", "passphrase": "secret"}),
    )
    .await;
    wait_for(&mut receiver, "wifi connected", |state| {
        matches!(state.wifi, WifiState::Connected { .. })
    })
    .await;

    // The wired link becomes routable: one event arms the debounce.
    {
        let mut inner = harness.wired_inner.lock().await;
        *inner = routable_eth0();
    }
    harness.wired.notify_daemon();
    tokio::time::sleep(Duration::from_millis(5)).await;
    assert!(
        matches!(
            receiver.borrow_and_update().state.wifi,
            WifiState::Connected { .. }
        ),
        "debounce must not have elapsed yet"
    );

    // No further event: the debounce timer disconnects Wi-Fi on its own.
    wait_for(
        &mut receiver,
        "wifi disconnected by prefer_wired",
        |state| matches!(state.wifi, WifiState::Disconnected),
    )
    .await;

    // The policy does not fight a manual reconnect while wired stays up.
    request(
        &harness,
        "wifi.connect",
        serde_json::json!({"ssid": "home", "passphrase": "secret"}),
    )
    .await;
    wait_for(&mut receiver, "wifi manually reconnected", |state| {
        matches!(state.wifi, WifiState::Connected { .. })
    })
    .await;
    tokio::time::sleep(Duration::from_millis(80)).await;
    harness.wired.notify_daemon();
    tokio::time::sleep(Duration::from_millis(150)).await;
    assert!(
        matches!(
            receiver.borrow_and_update().state.wifi,
            WifiState::Connected { .. }
        ),
        "manual reconnect must survive the wired link"
    );
}

/// Full fallback flow: policy-driven disconnect followed by autoconnect
/// when the wired link disappears.
#[tokio::test]
async fn prefer_wired_wireless_fallback() {
    let harness = harness(vec![home_network(true, false)], true).await;
    let mut receiver = harness.receiver.clone();

    request(
        &harness,
        "wifi.connect",
        serde_json::json!({"ssid": "home", "passphrase": "secret"}),
    )
    .await;
    wait_for(&mut receiver, "wifi connected", |state| {
        matches!(state.wifi, WifiState::Connected { .. })
    })
    .await;

    {
        let mut inner = harness.wired_inner.lock().await;
        *inner = routable_eth0();
    }
    harness.wired.notify_daemon();
    wait_for(
        &mut receiver,
        "wifi disconnected by prefer_wired",
        |state| matches!(state.wifi, WifiState::Disconnected),
    )
    .await;

    // Wired disappears: autoconnect brings Wi-Fi back.
    {
        let mut inner = harness.wired_inner.lock().await;
        *inner = WiredState::default();
    }
    harness.wired.notify_daemon();
    let snapshot = wait_for(&mut receiver, "wifi reconnected by fallback", |state| {
        matches!(state.wifi, WifiState::Connected { .. })
    })
    .await;
    assert!(matches!(
        snapshot.state.wifi,
        WifiState::Connected { ref ssid, .. } if ssid == "home"
    ));
}

/// The state hub publishes an initial event and monotonic revisions only
/// for actual changes — exercised through the subscription path the tray
/// uses.
#[tokio::test]
async fn subscriptions_get_an_initial_event_and_stable_revisions() {
    let harness = harness(vec![home_network(true, false)], false).await;
    let mut receiver = harness.receiver.clone();

    let first = receiver.borrow_and_update().clone();
    assert_eq!(first.revision, 1);
    assert_eq!(first.state, NettrayState::default());

    // The first refresh legitimately changes state (scan results appear).
    harness.wifi.notify_daemon();
    let populated = wait_for(&mut receiver, "scan results published", |state| {
        !state.wifi_networks.is_empty()
    })
    .await;
    assert_eq!(populated.revision, 2);

    // From here on, refreshes carry identical state and must not bump the
    // revision.
    harness.wifi.notify_daemon();
    harness.wired.notify_daemon();
    tokio::time::sleep(Duration::from_millis(80)).await;
    assert_eq!(
        receiver.borrow_and_update().revision,
        populated.revision,
        "unchanged state keeps the revision"
    );

    // A real change bumps it exactly once.
    request(
        &harness,
        "wifi.connect",
        serde_json::json!({"ssid": "home", "passphrase": "secret"}),
    )
    .await;
    let snapshot = wait_for(&mut receiver, "wifi connected", |state| {
        matches!(state.wifi, WifiState::Connected { .. })
    })
    .await;
    assert_eq!(snapshot.revision, populated.revision + 1);
}

/// VPN state changes flow through the backend monitor into the hub —
/// the tray lever depends on this path (found broken on hardware).
#[tokio::test]
async fn vpn_state_flows_through_the_monitor() {
    let harness = harness(Vec::new(), false).await;
    let mut receiver = harness.receiver.clone();

    // Initial refresh: the profile exists, down.
    harness.vpn.notify_daemon();
    let snapshot = wait_for(&mut receiver, "vpn profile published", |state| {
        !state.vpns.is_empty()
    })
    .await;
    assert!(matches!(
        snapshot.state.vpns.as_slice(),
        [nettray_core::types::VpnState::Down { profile, .. }]
            if profile == "office"
    ));

    // The backend flips state on its own: the monitor must republish.
    harness.vpn.set_up(true);
    let snapshot = wait_for(&mut receiver, "vpn up published", |state| {
        state
            .vpns
            .iter()
            .any(|vpn| matches!(vpn, nettray_core::types::VpnState::Up { .. }))
    })
    .await;
    assert!(matches!(
        snapshot.state.vpns.as_slice(),
        [nettray_core::types::VpnState::Up { profile, .. }]
            if profile == "office"
    ));

    // And back down.
    harness.vpn.set_up(false);
    wait_for(&mut receiver, "vpn down published", |state| {
        state
            .vpns
            .iter()
            .all(|vpn| matches!(vpn, nettray_core::types::VpnState::Down { .. }))
    })
    .await;
}

/// Airplane mode through the fake control surface: toggle flips the state
/// and the hub publishes it.
#[tokio::test]
async fn airplane_toggles_through_the_fake_control() {
    let harness = harness(Vec::new(), false).await;
    let mut receiver = harness.receiver.clone();

    let response = request(&harness, "airplane.toggle", serde_json::Value::Null).await;
    assert!(response.error.is_none());
    let snapshot = wait_for(&mut receiver, "airplane on", |state| {
        matches!(state.airplane, AirplaneModeState::On { .. })
    })
    .await;
    assert!(matches!(
        snapshot.state.airplane,
        AirplaneModeState::On { .. }
    ));

    let response = request(&harness, "airplane.toggle", serde_json::Value::Null).await;
    assert!(response.error.is_none());
    wait_for(&mut receiver, "airplane off", |state| {
        matches!(state.airplane, AirplaneModeState::Off)
    })
    .await;
}

/// A slow backend operation (an OpenVPN handshake) holds only its own
/// backend: state reads and other backends keep answering meanwhile.
#[tokio::test]
async fn a_slow_vpn_handshake_does_not_block_other_requests() {
    let harness = harness(Vec::new(), false).await;
    let handshake = harness.vpn.handshake.lock().await;

    let state = Arc::clone(&harness.state);
    let pending_up = tokio::spawn(async move {
        dispatch(
            state,
            Request::new("vpn.up", serde_json::json!({"profile": "office"})),
        )
        .await
    });
    tokio::time::sleep(Duration::from_millis(20)).await;
    assert!(!pending_up.is_finished(), "vpn.up waits for the handshake");

    let others = async {
        let state = request(&harness, "state.get", serde_json::Value::Null).await;
        let airplane = request(&harness, "airplane.toggle", serde_json::Value::Null).await;
        (state, airplane)
    };
    let (state, airplane) = tokio::time::timeout(Duration::from_secs(1), others)
        .await
        .expect("state.get and airplane.toggle must not wait for vpn.up");
    assert!(state.error.is_none());
    assert!(airplane.error.is_none());

    drop(handshake);
    let response = pending_up.await.expect("vpn.up task");
    assert!(
        response.error.is_none(),
        "vpn.up completes after the handshake"
    );
}

/// One unreachable backend does not fail `state.get`: its section keeps
/// the last known value and the others are still refreshed.
#[tokio::test]
async fn state_get_survives_an_unavailable_backend() {
    let harness = harness(vec![home_network(true, false)], false).await;
    harness.wired.failing.store(true, Ordering::SeqCst);

    let response = request(&harness, "state.get", serde_json::Value::Null).await;
    assert!(response.error.is_none(), "state.get must still answer");
    let snapshot: StateSnapshot =
        serde_json::from_value(response.result.expect("snapshot")).expect("snapshot shape");
    assert!(
        !snapshot.state.wifi_networks.is_empty(),
        "the healthy wifi backend is refreshed"
    );
    assert_eq!(snapshot.state.wired, WiredState::default());
}

/// A burst of backend signals (one per changed D-Bus property) costs one
/// refresh, not one per signal.
#[tokio::test]
async fn bursts_of_backend_events_are_coalesced() {
    let harness = harness(vec![home_network(true, false)], false).await;
    let mut receiver = harness.receiver.clone();
    let before = harness.wifi.status_reads.load(Ordering::SeqCst);

    for _ in 0..10 {
        harness.wifi.notify_daemon();
    }
    wait_for(&mut receiver, "scan results published", |state| {
        !state.wifi_networks.is_empty()
    })
    .await;
    tokio::time::sleep(Duration::from_millis(150)).await;

    let reads = harness.wifi.status_reads.load(Ordering::SeqCst) - before;
    assert_eq!(reads, 1, "ten signals in one burst must refresh once");
}

/// `vpn.up` accepts the profile's kind, and rejects a kind it does not know.
#[tokio::test]
async fn vpn_requests_take_an_optional_kind() {
    let harness = harness(Vec::new(), false).await;

    let response = request(
        &harness,
        "vpn.up",
        serde_json::json!({"profile": "office", "kind": "WireGuard"}),
    )
    .await;
    assert!(response.error.is_none(), "the profile's own kind routes");

    let response = request(
        &harness,
        "vpn.down",
        serde_json::json!({"profile": "office", "kind": "IPsec"}),
    )
    .await;
    assert_eq!(
        response.error.expect("unknown kind").code,
        ErrorCode::InvalidParams
    );
}

/// Polls `condition`, for things that do not change the published state.
async fn wait_until(description: &str, condition: impl Fn() -> bool) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    while !condition() {
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out waiting for {description}"
        );
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

fn portal_of(state: &NettrayState) -> Option<PortalState> {
    match &state.wifi {
        WifiState::Connected { portal, .. } => Some(portal.clone()),
        _ => None,
    }
}

fn captive(url: &str) -> PortalState {
    PortalState::Captive {
        url: url.to_string(),
    }
}

/// Connected to a network with a portal → the state carries the sign-in
/// URL, Wi-Fi refreshes keep it, and signing in clears it.
#[tokio::test]
async fn a_captive_portal_follows_the_connected_network() {
    let portal = FakePortal::new(ProbeResult::Captive("http://portal.test/login".to_string()));
    let harness = harness_with_portal(
        vec![guest_network(false, false)],
        false,
        Some(portal.clone()),
    )
    .await;
    let mut receiver = harness.receiver.clone();

    let response = request(
        &harness,
        "wifi.connect",
        serde_json::json!({"ssid": "guest"}),
    )
    .await;
    assert!(response.error.is_none());
    wait_for(&mut receiver, "captive portal", |state| {
        portal_of(state) == Some(captive("http://portal.test/login"))
    })
    .await;

    // iwd knows nothing about portals: a Wi-Fi refresh keeps the verdict,
    // and Wi-Fi answers carry it too.
    harness.wifi.notify_daemon();
    let response = request(&harness, "wifi.scan", serde_json::Value::Null).await;
    let status: WifiStatus = serde_json::from_value(response.result.expect("scan result")).unwrap();
    assert!(matches!(
        status.state,
        WifiState::Connected {
            portal: PortalState::Captive { .. },
            ..
        }
    ));
    assert_eq!(
        portal_of(&harness.state.subscribe().borrow().state),
        Some(captive("http://portal.test/login"))
    );

    // Signing in: the recheck sees the network open.
    portal.answer(ProbeResult::Online);
    wait_for(&mut receiver, "portal cleared", |state| {
        portal_of(state) == Some(PortalState::None)
    })
    .await;
}

/// A new connection starts without a portal; the verdict belongs to the
/// network it was found on.
#[tokio::test]
async fn the_portal_verdict_is_forgotten_on_disconnect() {
    let portal = FakePortal::new(ProbeResult::Captive("http://portal.test/".to_string()));
    let harness = harness_with_portal(
        vec![guest_network(false, false)],
        false,
        Some(portal.clone()),
    )
    .await;
    let mut receiver = harness.receiver.clone();

    request(
        &harness,
        "wifi.connect",
        serde_json::json!({"ssid": "guest"}),
    )
    .await;
    wait_for(&mut receiver, "captive portal", |state| {
        matches!(portal_of(state), Some(PortalState::Captive { .. }))
    })
    .await;

    request(&harness, "wifi.disconnect", serde_json::Value::Null).await;
    wait_for(&mut receiver, "disconnected", |state| {
        matches!(state.wifi, WifiState::Disconnected)
    })
    .await;

    // Reconnect to a network that is now open: the old verdict is gone.
    portal.answer(ProbeResult::Online);
    let response = request(
        &harness,
        "wifi.connect",
        serde_json::json!({"ssid": "guest"}),
    )
    .await;
    let status: WifiStatus =
        serde_json::from_value(response.result.expect("connect result")).unwrap();
    assert!(matches!(
        status.state,
        WifiState::Connected {
            portal: PortalState::None,
            ..
        }
    ));
    let checks = portal.checks.load(Ordering::SeqCst);
    wait_until("checked again", || {
        portal.checks.load(Ordering::SeqCst) > checks
    })
    .await;
    tokio::time::sleep(Duration::from_millis(30)).await;
    assert_eq!(
        portal_of(&harness.state.subscribe().borrow().state),
        Some(PortalState::None)
    );
}

/// A check that cannot run (no address yet, DNS failing) is retried.
#[tokio::test]
async fn a_portal_check_that_cannot_run_is_retried() {
    let portal = FakePortal::new(ProbeResult::Unavailable("no address yet".to_string()));
    let harness = harness_with_portal(
        vec![guest_network(false, false)],
        false,
        Some(portal.clone()),
    )
    .await;
    let mut receiver = harness.receiver.clone();

    request(
        &harness,
        "wifi.connect",
        serde_json::json!({"ssid": "guest"}),
    )
    .await;
    wait_until("a retried check", || {
        portal.checks.load(Ordering::SeqCst) >= 2
    })
    .await;
    assert_eq!(
        portal_of(&receiver.borrow().state),
        Some(PortalState::None),
        "a check that could not run changes nothing"
    );

    portal.answer(ProbeResult::Captive("http://portal.test/".to_string()));
    wait_for(&mut receiver, "captive portal after a retry", |state| {
        matches!(portal_of(state), Some(PortalState::Captive { .. }))
    })
    .await;
}

/// The portal API says the session is time-limited → the network is open
/// until then, and checked again when it ends, so the returning portal is
/// noticed without a network change.
#[tokio::test]
async fn a_time_limited_session_is_checked_again_when_it_ends() {
    let portal = FakePortal::new(ProbeResult::OnlineFor(Duration::from_millis(60)));
    let harness = harness_with_portal(
        vec![guest_network(false, false)],
        false,
        Some(portal.clone()),
    )
    .await;
    let mut receiver = harness.receiver.clone();

    request(
        &harness,
        "wifi.connect",
        serde_json::json!({"ssid": "guest"}),
    )
    .await;
    wait_until("the first check", || {
        portal.checks.load(Ordering::SeqCst) >= 1
    })
    .await;
    assert_eq!(portal_of(&receiver.borrow().state), Some(PortalState::None));

    // The session ends: the portal is back, and the next check sees it.
    portal.answer(ProbeResult::Captive(
        "https://portal.test/renew".to_string(),
    ));
    wait_for(
        &mut receiver,
        "the portal after the session ends",
        |state| portal_of(state) == Some(captive("https://portal.test/renew")),
    )
    .await;
}

/// A session that is already over is not checked in a tight loop: the
/// recheck interval is the shortest wait.
#[tokio::test]
async fn an_ended_session_is_checked_no_faster_than_the_recheck() {
    let portal = FakePortal::new(ProbeResult::OnlineFor(Duration::ZERO));
    let harness = harness_with_portal(
        vec![guest_network(false, false)],
        false,
        Some(portal.clone()),
    )
    .await;

    request(
        &harness,
        "wifi.connect",
        serde_json::json!({"ssid": "guest"}),
    )
    .await;
    wait_until("the first check", || {
        portal.checks.load(Ordering::SeqCst) >= 1
    })
    .await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    // With a 20 ms recheck, 100 ms leaves room for about five checks.
    let checks = portal.checks.load(Ordering::SeqCst);
    assert!((2..=7).contains(&checks), "{checks} checks in 100 ms");
}

/// `wifi.known` lists every saved network, sorted by name and security.
#[tokio::test]
async fn saved_networks_are_listed_in_order() {
    let harness = harness(vec![guest_network(true, false)], false).await;
    harness.wifi.save("work", KnownWifiSecurity::Wpa8021x).await;
    harness.wifi.save("guest", KnownWifiSecurity::Psk).await;
    harness.wifi.save("guest", KnownWifiSecurity::Open).await;

    let response = request(&harness, "wifi.known", serde_json::Value::Null).await;
    let known: Vec<KnownWifiNetwork> =
        serde_json::from_value(response.result.expect("known result")).unwrap();
    let order: Vec<_> = known
        .iter()
        .map(|network| (network.name.as_str(), network.security))
        .collect();
    assert_eq!(
        order,
        [
            ("guest", KnownWifiSecurity::Open),
            ("guest", KnownWifiSecurity::Psk),
            ("work", KnownWifiSecurity::Wpa8021x),
        ]
    );
}

/// Forgetting the connected network disconnects it, and the state says so.
#[tokio::test]
async fn forgetting_the_connected_network_disconnects_it() {
    let harness = harness(vec![guest_network(true, false)], false).await;
    harness.wifi.save("guest", KnownWifiSecurity::Open).await;
    let mut receiver = harness.receiver.clone();
    request(
        &harness,
        "wifi.connect",
        serde_json::json!({"ssid": "guest"}),
    )
    .await;
    wait_for(&mut receiver, "connected", |state| {
        matches!(state.wifi, WifiState::Connected { .. })
    })
    .await;

    let response = request(
        &harness,
        "wifi.forget",
        serde_json::json!({"ssid": "guest"}),
    )
    .await;
    assert!(response.error.is_none(), "{:?}", response.error);
    let status: WifiStatus =
        serde_json::from_value(response.result.expect("forget result")).unwrap();
    assert_eq!(status.state, WifiState::Disconnected);
    assert!(!status.networks[0].known);
    wait_for(&mut receiver, "disconnected", |state| {
        matches!(state.wifi, WifiState::Disconnected)
    })
    .await;

    let response = request(&harness, "wifi.known", serde_json::Value::Null).await;
    assert_eq!(response.result, Some(serde_json::json!([])));
}

/// A name saved with two security types needs one; unknown names and
/// security values are invalid parameters, and change nothing.
#[tokio::test]
async fn forgetting_needs_an_unambiguous_saved_network() {
    let harness = harness(vec![], false).await;
    harness.wifi.save("guest", KnownWifiSecurity::Psk).await;
    harness.wifi.save("guest", KnownWifiSecurity::Open).await;

    for (params, message) in [
        (
            serde_json::json!({"ssid": "guest"}),
            "guest is saved as open and psk; specify its security",
        ),
        (
            serde_json::json!({"ssid": "nowhere"}),
            "no saved Wi-Fi network named nowhere",
        ),
        (
            serde_json::json!({"ssid": "guest", "security": "Wep"}),
            "security must be \"Open\", \"Psk\", \"8021x\" or \"Hotspot\", not \"Wep\"",
        ),
        (serde_json::json!({}), "ssid parameter is required"),
    ] {
        let response = request(&harness, "wifi.forget", params.clone()).await;
        let error = response.error.expect("an error");
        assert_eq!(error.code, ErrorCode::InvalidParams, "{params}");
        assert_eq!(error.message, message);
    }
    assert_eq!(harness.wifi.inner.lock().await.saved.len(), 2);

    let response = request(
        &harness,
        "wifi.forget",
        serde_json::json!({"ssid": "guest", "security": "Psk"}),
    )
    .await;
    assert!(response.error.is_none(), "{:?}", response.error);
    let saved = harness.wifi.inner.lock().await.saved.clone();
    assert_eq!(saved.len(), 1);
    assert_eq!(saved[0].security, KnownWifiSecurity::Open);
}
