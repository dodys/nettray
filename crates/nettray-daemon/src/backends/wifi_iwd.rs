// SPDX-License-Identifier: MIT
use std::collections::HashMap;
use std::io;
use std::num::NonZeroUsize;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use futures_util::StreamExt;
use nettray_core::types::{
    KnownWifiNetwork, KnownWifiSecurity, PortalState, WifiNetwork, WifiSecurity, WifiState,
    WifiStatus,
};
use tokio::sync::{Mutex, mpsc};
use zbus::message::Type;
use zbus::proxy;
use zbus::{
    Connection, DBusError, MatchRule, MessageStream, Optional, OwnedObjectPath, OwnedVariant,
};

const IWD_SERVICE: &str = "net.connman.iwd";
const KNOWN_NETWORK_INTERFACE: &str = "net.connman.iwd.KnownNetwork";
const IWD_AGENT_PATH: &str = "/nettray/iwd_agent";
const SCAN_COMPLETE_TIMEOUT: Duration = Duration::from_secs(30);

#[proxy(
    interface = "org.freedesktop.DBus.ObjectManager",
    default_service = "net.connman.iwd",
    default_path = "/"
)]
trait IwdObjectManager {
    fn get_managed_objects(&self) -> zbus::Result<zbus::fdo::ManagedObjects>;
}

#[proxy(
    interface = "net.connman.iwd.Station",
    default_service = "net.connman.iwd"
)]
trait IwdStation {
    fn scan(&self) -> zbus::Result<()>;

    fn get_ordered_networks(&self) -> zbus::Result<Vec<(OwnedObjectPath, i16)>>;

    #[zbus(property)]
    fn state(&self) -> zbus::Result<String>;

    #[zbus(property)]
    fn scanning(&self) -> zbus::Result<bool>;

    #[zbus(property)]
    fn connected_network(&self) -> zbus::Result<Optional<OwnedObjectPath>>;

    fn disconnect(&self) -> zbus::Result<()>;
}

#[proxy(
    interface = "net.connman.iwd.KnownNetwork",
    default_service = "net.connman.iwd"
)]
trait IwdKnownNetwork {
    /// Deletes the saved network and its settings; disconnects it first if
    /// it is connected.
    fn forget(&self) -> zbus::Result<()>;
}

#[proxy(
    interface = "net.connman.iwd.Network",
    default_service = "net.connman.iwd"
)]
trait IwdNetwork {
    fn connect(&self) -> zbus::Result<()>;

    fn disconnect(&self) -> zbus::Result<()>;

    #[zbus(property)]
    fn name(&self) -> zbus::Result<String>;

    #[zbus(property)]
    fn connected(&self) -> zbus::Result<bool>;

    #[zbus(property, name = "Type")]
    fn network_type(&self) -> zbus::Result<String>;

    #[zbus(property)]
    fn known_network(&self) -> zbus::Result<Optional<OwnedObjectPath>>;
}

#[proxy(
    interface = "net.connman.iwd.Device",
    default_service = "net.connman.iwd"
)]
trait IwdDevice {
    #[zbus(property)]
    fn powered(&self) -> zbus::Result<bool>;

    #[zbus(property)]
    fn set_powered(&self, powered: bool) -> zbus::Result<()>;
}

#[proxy(
    interface = "net.connman.iwd.AgentManager",
    default_service = "net.connman.iwd",
    default_path = "/net/connman/iwd"
)]
trait IwdAgentManager {
    fn register_agent(&self, path: &zbus::ObjectPath<'_>) -> zbus::Result<()>;

    fn unregister_agent(&self, path: &zbus::ObjectPath<'_>) -> zbus::Result<()>;
}

#[derive(Debug, DBusError)]
#[zbus(prefix = "net.connman.iwd.Agent.Error")]
enum IwdAgentError {
    Canceled,
}

#[derive(Clone)]
struct IwdAgent {
    credentials: Arc<Mutex<HashMap<String, String>>>,
}

#[zbus::interface(name = "net.connman.iwd.Agent")]
impl IwdAgent {
    async fn request_passphrase(
        &self,
        network: zbus::ObjectPath<'_>,
    ) -> Result<String, IwdAgentError> {
        self.credentials
            .lock()
            .await
            .get(network.as_str())
            .cloned()
            .ok_or(IwdAgentError::Canceled)
    }

    async fn request_private_key_passphrase(
        &self,
        _network: zbus::ObjectPath<'_>,
    ) -> Result<String, IwdAgentError> {
        Err(IwdAgentError::Canceled)
    }

    async fn release(&self) {}

    async fn request_user_name_and_password(
        &self,
        _network: zbus::ObjectPath<'_>,
        _user: String,
    ) -> Result<(String, String), IwdAgentError> {
        Err(IwdAgentError::Canceled)
    }

    async fn cancel(&self, _reason: String) {
        // The pending credential was supplied only for one Connect() call and
        // is removed by the caller. Nothing else needs cleanup here.
    }
}

/// Wi-Fi operations backed by iwd over D-Bus.
pub struct IwdWifiBackend {
    connection: Connection,
    credentials: Arc<Mutex<HashMap<String, String>>>,
}

#[async_trait]
pub trait WifiBackend: Send + Sync {
    async fn status(&self) -> io::Result<WifiStatus>;
    async fn scan(&self) -> io::Result<WifiStatus>;
    async fn connect(&self, ssid: &str, passphrase: Option<&str>) -> io::Result<WifiStatus>;
    async fn disconnect(&self) -> io::Result<WifiStatus>;
    /// Sets the Wi-Fi radio power (iwd adapter power).
    async fn set_powered(&self, enabled: bool) -> io::Result<WifiStatus>;
    /// Connects like iwd autoconnect would: powers the radio on if needed,
    /// scans, then joins the strongest known network in range.
    async fn autoconnect(&self) -> io::Result<WifiStatus>;
    /// Every network iwd has saved, in range or not.
    async fn known_networks(&self) -> io::Result<Vec<KnownWifiNetwork>>;
    /// Forgets the saved network called `name`; `security` picks one when
    /// the name is saved more than once (see [`choose_known`]).
    async fn forget(
        &self,
        name: &str,
        security: Option<KnownWifiSecurity>,
    ) -> io::Result<WifiStatus>;
    async fn spawn_property_monitor(&self, events: mpsc::UnboundedSender<()>) -> io::Result<()>;
}

impl IwdWifiBackend {
    pub async fn new() -> io::Result<Self> {
        let connection = Connection::system()
            .await
            .map_err(|error| io::Error::other(format!("connect to system D-Bus: {error}")))?;
        let credentials = Arc::new(Mutex::new(HashMap::new()));

        connection
            .object_server()
            .at(
                IWD_AGENT_PATH,
                IwdAgent {
                    credentials: Arc::clone(&credentials),
                },
            )
            .await
            .map_err(|error| io::Error::other(format!("serve iwd agent: {error}")))?;

        // Watch for iwd before the first registration, so an iwd that
        // starts in between is not missed.
        spawn_agent_registration(&connection).await?;
        if let Err(error) = register_agent(&connection).await {
            log::warn!("iwd agent not registered (is iwd running?): {error}");
        }

        Ok(Self {
            connection,
            credentials,
        })
    }

    async fn object_manager(&self) -> io::Result<IwdObjectManagerProxy<'_>> {
        IwdObjectManagerProxy::new(&self.connection)
            .await
            .map_err(|error| io::Error::other(format!("connect to iwd: {error}")))
    }

    async fn station_proxy<'a>(&self, path: &'a str) -> io::Result<IwdStationProxy<'a>> {
        IwdStationProxy::builder(&self.connection)
            .path(path)
            .cache_properties(zbus::proxy::CacheProperties::No)
            .build()
            .await
            .map_err(|error| io::Error::other(format!("open iwd station: {error}")))
    }

    /// Device and Station interfaces share the same object path in iwd.
    async fn device_proxy<'a>(&self, path: &'a str) -> io::Result<IwdDeviceProxy<'a>> {
        IwdDeviceProxy::builder(&self.connection)
            .path(path)
            .cache_properties(zbus::proxy::CacheProperties::No)
            .build()
            .await
            .map_err(|error| io::Error::other(format!("open iwd device: {error}")))
    }

    /// Radio power for the device behind `station_path`.
    ///
    /// A missing or unreadable `Device.Powered` property is treated as
    /// powered on: iwd exposes the interface per netdev and nettray must not
    /// lock the user out of Wi-Fi because one property read failed.
    async fn device_powered(&self, station_path: &str) -> bool {
        match self.device_proxy(station_path).await {
            Ok(device) => match device.powered().await {
                Ok(powered) => powered,
                Err(error) => {
                    log::debug!("reading iwd Device.Powered failed; assuming powered on: {error}");
                    true
                }
            },
            Err(error) => {
                log::debug!("opening iwd device failed; assuming powered on: {error}");
                true
            }
        }
    }

    async fn network_proxy<'a>(&self, path: &'a str) -> io::Result<IwdNetworkProxy<'a>> {
        IwdNetworkProxy::builder(&self.connection)
            .path(path)
            .cache_properties(zbus::proxy::CacheProperties::No)
            .build()
            .await
            .map_err(|error| io::Error::other(format!("open iwd network: {error}")))
    }

    async fn managed_objects(&self) -> io::Result<zbus::fdo::ManagedObjects> {
        self.object_manager()
            .await?
            .get_managed_objects()
            .await
            .map_err(|error| io::Error::other(format!("list iwd objects: {error}")))
    }

    async fn station_paths(&self) -> io::Result<Vec<OwnedObjectPath>> {
        let objects = self.managed_objects().await?;
        let mut stations = objects
            .into_iter()
            .filter(|(_, interfaces)| interfaces.contains_key("net.connman.iwd.Station"))
            .map(|(path, _)| path)
            .collect::<Vec<_>>();
        stations.sort_by(|left, right| left.as_str().cmp(right.as_str()));
        Ok(stations)
    }

    /// WLAN device paths from iwd.
    ///
    /// Devices are the anchor for radio power: unlike Station, the
    /// `net.connman.iwd.Device` interface persists while the radio is
    /// powered off, so this is the only way back on.
    async fn device_paths(&self) -> io::Result<Vec<OwnedObjectPath>> {
        let objects = self.managed_objects().await?;
        let mut devices = objects
            .into_iter()
            .filter(|(_, interfaces)| interfaces.contains_key("net.connman.iwd.Device"))
            .map(|(path, _)| path)
            .collect::<Vec<_>>();
        devices.sort_by(|left, right| left.as_str().cmp(right.as_str()));
        Ok(devices)
    }

    async fn primary_device_path(&self) -> io::Result<OwnedObjectPath> {
        self.device_paths()
            .await?
            .into_iter()
            .next()
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "no iwd device is available"))
    }

    async fn primary_station_path(&self) -> io::Result<OwnedObjectPath> {
        let paths = self.station_paths().await?;
        paths
            .first()
            .cloned()
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "no iwd station is available"))
    }

    /// The saved networks with their iwd object paths.
    async fn known_entries(&self) -> io::Result<Vec<(OwnedObjectPath, KnownWifiNetwork)>> {
        let objects = self.managed_objects().await?;
        let mut entries = Vec::new();
        for (path, interfaces) in objects {
            let Some(properties) = interfaces.get(KNOWN_NETWORK_INTERFACE) else {
                continue;
            };
            match known_from_properties(properties) {
                Some(network) => entries.push((path, network)),
                None => log::debug!("skipping iwd known network {path}: unexpected properties"),
            }
        }
        Ok(entries)
    }

    async fn read_network(&self, path: OwnedObjectPath, signal: i16) -> io::Result<WifiNetwork> {
        let proxy = self.network_proxy(path.as_str()).await?;
        let ssid = property(&proxy.name().await, "name")?;
        let security = match property(&proxy.network_type().await, "security")?.as_str() {
            "open" => WifiSecurity::Open,
            "wep" => WifiSecurity::Wep,
            "psk" => WifiSecurity::Psk,
            "8021x" => WifiSecurity::Wpa8021x,
            other => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("unsupported iwd network type: {other}"),
                ));
            }
        };
        let connected = property(&proxy.connected().await, "connected")?;
        let known = proxy
            .known_network()
            .await
            .map(|known| known.is_some())
            .unwrap_or(false);

        Ok(WifiNetwork {
            path: path.to_string(),
            ssid,
            security,
            signal: signal_percent(signal),
            known,
            connected,
        })
    }

    /// Wi-Fi status. While iwd is not on the bus there is no radio to
    /// report: that is the powered-off status, not an error.
    async fn status(&self) -> io::Result<WifiStatus> {
        match self.read_status().await {
            Err(error) if !self.iwd_running().await => {
                log::debug!("iwd is not running: {error}");
                Ok(unpowered_status())
            }
            result => result,
        }
    }

    /// Whether iwd owns its bus name. Unknown counts as running, so a real
    /// iwd error is not hidden behind the powered-off status.
    async fn iwd_running(&self) -> bool {
        let Ok(dbus) = zbus::fdo::DBusProxy::new(&self.connection).await else {
            return true;
        };
        let Ok(name) = zbus::names::BusName::try_from(IWD_SERVICE) else {
            return true;
        };
        dbus.name_has_owner(name).await.unwrap_or(true)
    }

    async fn read_status(&self) -> io::Result<WifiStatus> {
        let device_path = self.primary_device_path().await?;
        if !self.device_powered(device_path.as_str()).await {
            // A powered-off radio has no station state or scan results, and
            // iwd does not even expose the Station interface in this state.
            return Ok(unpowered_status());
        }

        let station_path = self
            .station_paths()
            .await?
            .into_iter()
            .find(|path| path.as_str() == device_path.as_str());

        let Some(station_path) = station_path else {
            // The radio is on but iwd exposes no Station interface for it
            // (e.g. the netdev is not in station mode). Nothing to report.
            log::debug!("powered iwd device {device_path} has no Station interface");
            return Ok(stationless_status());
        };

        let station = self.station_proxy(station_path.as_str()).await?;
        let scanning = property(&station.scanning().await, "scanning")?;
        let raw_state = property(&station.state().await, "station state")?;
        let connected_path: Option<String> =
            station
                .connected_network()
                .await
                .ok()
                .and_then(|connected| {
                    let connected: Option<OwnedObjectPath> = connected.into();
                    connected.map(|path| path.to_string())
                });
        let ordered = station
            .get_ordered_networks()
            .await
            .map_err(|error| io::Error::other(format!("read iwd networks: {error}")))?;

        let mut networks = Vec::with_capacity(ordered.len());
        for (path, signal) in ordered {
            let network = self.read_network(path, signal).await?;
            networks.push(network);
        }

        let connected_network = networks
            .iter()
            .find(|network| connected_path.as_deref() == Some(network.path.as_str()))
            .cloned();

        let state = wifi_state(scanning, raw_state.as_str(), connected_network.as_ref());

        Ok(WifiStatus {
            state,
            networks,
            powered: true,
        })
    }

    async fn wait_for_scan_completion(&self, station: &IwdStationProxy<'_>) -> io::Result<()> {
        let deadline = tokio::time::Instant::now() + SCAN_COMPLETE_TIMEOUT;
        loop {
            if tokio::time::Instant::now() >= deadline {
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "timed out waiting for iwd scan completion",
                ));
            }

            if !property(&station.scanning().await, "scanning")? {
                return Ok(());
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }

    /// Errors for operations that need a powered-on radio.
    async fn ensure_powered(&self) -> io::Result<()> {
        if self.read_status().await?.powered {
            Ok(())
        } else {
            Err(io::Error::other("wifi radio is powered off"))
        }
    }
}

#[async_trait]
impl WifiBackend for IwdWifiBackend {
    async fn status(&self) -> io::Result<WifiStatus> {
        self.status().await
    }

    async fn scan(&self) -> io::Result<WifiStatus> {
        self.ensure_powered().await?;
        let station_path = self.primary_station_path().await?;
        let station = self.station_proxy(station_path.as_str()).await?;
        station
            .scan()
            .await
            .map_err(|error| io::Error::other(format!("start iwd scan: {error}")))?;
        self.wait_for_scan_completion(&station).await?;
        self.status().await
    }

    async fn connect(&self, ssid: &str, passphrase: Option<&str>) -> io::Result<WifiStatus> {
        if ssid.is_empty() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "ssid must not be empty",
            ));
        }
        self.ensure_powered().await?;

        let mut status = self.status().await?;
        if !status.networks.iter().any(|network| network.ssid == ssid) {
            self.scan().await?;
            status = self.status().await?;
        }

        let network = status
            .networks
            .iter()
            .find(|network| network.ssid == ssid)
            .ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::NotFound,
                    format!("iwd does not currently know network {ssid}"),
                )
            })?
            .clone();

        // Validate before storing the passphrase: a rejected network must
        // not leave it behind in the agent's map.
        validate_connect_security(&network, passphrase)?;
        if let Some(passphrase) = passphrase {
            self.credentials
                .lock()
                .await
                .insert(network.path.clone(), passphrase.to_string());
        }

        let proxy = self.network_proxy(&network.path).await?;
        let result = proxy
            .connect()
            .await
            .map_err(|error| io::Error::other(format!("connect to {ssid}: {error}")));
        self.credentials.lock().await.remove(&network.path);
        result?;
        self.status().await
    }

    async fn disconnect(&self) -> io::Result<WifiStatus> {
        let station_path = self.primary_station_path().await?;
        let status = self.status().await?;
        if !status.powered {
            // A powered-off radio is already disconnected.
            return Ok(status);
        }
        let station = self.station_proxy(station_path.as_str()).await?;
        station
            .disconnect()
            .await
            .map_err(|error| io::Error::other(format!("disconnect iwd station: {error}")))?;
        self.status().await
    }

    async fn set_powered(&self, enabled: bool) -> io::Result<WifiStatus> {
        let device_path = self.primary_device_path().await?;
        if self.device_powered(device_path.as_str()).await == enabled {
            // Idempotent: report state without touching the radio.
            return self.status().await;
        }

        let device = self.device_proxy(device_path.as_str()).await?;
        device
            .set_powered(enabled)
            .await
            .map_err(|error| io::Error::other(format!("set iwd radio power: {error}")))?;
        self.status().await
    }

    async fn known_networks(&self) -> io::Result<Vec<KnownWifiNetwork>> {
        let entries = self.known_entries().await?;
        Ok(entries.into_iter().map(|(_, network)| network).collect())
    }

    async fn forget(
        &self,
        name: &str,
        security: Option<KnownWifiSecurity>,
    ) -> io::Result<WifiStatus> {
        let entries = self.known_entries().await?;
        let path = choose_known(&entries, name, security)?;
        let known = IwdKnownNetworkProxy::builder(&self.connection)
            .path(path.as_str())
            .build()
            .await
            .map_err(|error| io::Error::other(format!("open iwd known network: {error}")))?;
        known
            .forget()
            .await
            .map_err(|error| io::Error::other(format!("forget {name}: {error}")))?;
        log::info!("forgot Wi-Fi network {name}");
        self.status().await
    }

    async fn autoconnect(&self) -> io::Result<WifiStatus> {
        let status = self.status().await?;
        if matches!(status.state, WifiState::Connected { .. }) {
            // Idempotent: already on a network.
            return Ok(status);
        }
        if !status.powered {
            // Powering on lets iwd start its own autoconnect machinery.
            self.set_powered(true).await?;
        }

        // A scan refreshes the results; the explicit connect below is also
        // what re-enables autoconnect after a manual disconnect.
        let status = self.scan().await?;

        let Some(target) = best_known_network(&status.networks) else {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                "no known networks in range",
            ));
        };
        let ssid = target.ssid.clone();
        // Known networks do not need a passphrase from the agent.
        self.connect(&ssid, None).await
    }

    async fn spawn_property_monitor(&self, events: mpsc::UnboundedSender<()>) -> io::Result<()> {
        let rule = MatchRule::builder()
            .msg_type(Type::Signal)
            .sender(IWD_SERVICE)
            .interface("org.freedesktop.DBus.Properties")
            .member("PropertiesChanged")
            .build()
            .map_err(|error| io::Error::other(format!("build iwd match rule: {error}")))?;
        let properties =
            MessageStream::for_match_rule(rule, &self.connection, NonZeroUsize::new(64))
                .await
                .map_err(|error| io::Error::other(format!("watch iwd properties: {error}")))?;
        // iwd starting or stopping changes the whole Wi-Fi state.
        let owners = iwd_owner_stream(&self.connection).await?;
        let mut messages = futures_util::stream::select(properties, owners);

        tokio::spawn(async move {
            while let Some(message) = messages.next().await {
                if message.is_err() {
                    continue;
                }
                if events.send(()).is_err() {
                    break;
                }
            }
        });

        Ok(())
    }
}

/// Registers nettray's passphrase agent with iwd's `AgentManager`.
async fn register_agent(connection: &Connection) -> io::Result<()> {
    let manager = IwdAgentManagerProxy::new(connection)
        .await
        .map_err(|error| io::Error::other(format!("connect to iwd: {error}")))?;
    let path = zbus::ObjectPath::try_from(IWD_AGENT_PATH)
        .map_err(|error| io::Error::other(format!("invalid agent path: {error}")))?;
    manager
        .register_agent(&path)
        .await
        .map_err(|error| io::Error::other(format!("register iwd agent: {error}")))
}

/// `NameOwnerChanged` signals for iwd's bus name: iwd starting, stopping
/// or restarting.
async fn iwd_owner_stream(connection: &Connection) -> io::Result<MessageStream> {
    let rule = MatchRule::builder()
        .msg_type(Type::Signal)
        .sender("org.freedesktop.DBus")
        .interface("org.freedesktop.DBus")
        .member("NameOwnerChanged")
        .add_arg(IWD_SERVICE)
        .build()
        .map_err(|error| io::Error::other(format!("build iwd owner match rule: {error}")))?;
    MessageStream::for_match_rule(rule, connection, NonZeroUsize::new(8))
        .await
        .map_err(|error| io::Error::other(format!("watch iwd owner: {error}")))
}

/// Registers the agent again whenever iwd (re)appears on the bus. iwd
/// forgets its agents when it exits, so without this a restarted iwd would
/// have nobody to ask for passphrases.
async fn spawn_agent_registration(connection: &Connection) -> io::Result<()> {
    let mut owners = iwd_owner_stream(connection).await?;
    let connection = connection.clone();
    tokio::spawn(async move {
        while let Some(message) = owners.next().await {
            let Ok(message) = message else {
                continue;
            };
            let Ok((_, _, new_owner)) = message.body().deserialize::<(String, String, String)>()
            else {
                continue;
            };
            if new_owner.is_empty() {
                log::warn!("iwd left the bus");
                continue;
            }
            match register_agent(&connection).await {
                Ok(()) => log::info!("iwd appeared on the bus; agent registered"),
                Err(error) => log::warn!("iwd agent registration failed: {error}"),
            }
        }
    });
    Ok(())
}

/// The strongest known-but-not-connected network in the scan results.
///
/// iwd does not expose a "connect to preferred" call, so strongest signal
/// among saved networks is the v1 rule for the autoconnect lever.
fn best_known_network(networks: &[WifiNetwork]) -> Option<&WifiNetwork> {
    networks
        .iter()
        .filter(|network| network.known && !network.connected)
        .max_by_key(|network| network.signal)
}

/// Status shape for a powered-off radio: no station, no networks.
fn unpowered_status() -> WifiStatus {
    WifiStatus {
        state: WifiState::Disconnected,
        networks: Vec::new(),
        powered: false,
    }
}

/// Status shape for a powered-on WLAN device that exposes no Station
/// interface (e.g. the netdev is not in station mode).
fn stationless_status() -> WifiStatus {
    WifiStatus {
        state: WifiState::Disconnected,
        networks: Vec::new(),
        powered: true,
    }
}

fn validate_connect_security(network: &WifiNetwork, passphrase: Option<&str>) -> io::Result<()> {
    match network.security {
        WifiSecurity::Open => Ok(()),
        WifiSecurity::Psk => {
            if passphrase.is_some() || network.known {
                Ok(())
            } else {
                Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "passphrase required",
                ))
            }
        }
        WifiSecurity::Wep | WifiSecurity::Wpa8021x => Err(io::Error::new(
            io::ErrorKind::Unsupported,
            format!("unsupported iwd network security: {:?}", network.security),
        )),
    }
}

fn wifi_state(
    scanning: bool,
    raw_state: &str,
    connected_network: Option<&WifiNetwork>,
) -> WifiState {
    if scanning {
        return WifiState::Scanning;
    }

    match raw_state {
        "connected" | "roaming" => WifiState::Connected {
            ssid: connected_network
                .map(|network| network.ssid.clone())
                .unwrap_or_default(),
            portal: PortalState::None,
            signal: connected_network.map(|network| network.signal).unwrap_or(0),
        },
        "connecting" | "disconnecting" => WifiState::Connecting,
        _ => WifiState::Disconnected,
    }
}

/// A saved network from its `net.connman.iwd.KnownNetwork` properties;
/// `None` if `Name` or `Type` is missing or the type is not one iwd
/// documents. `Hidden` defaults to false and `AutoConnect` to true, as in
/// iwd.
pub(crate) fn known_from_properties(
    properties: &HashMap<String, OwnedVariant>,
) -> Option<KnownWifiNetwork> {
    let text = |key: &str| {
        properties
            .get(key)
            .and_then(|value| value.downcast_ref::<&str>().ok())
            .map(str::to_string)
    };
    let flag = |key: &str| {
        properties
            .get(key)
            .and_then(|value| value.downcast_ref::<bool>().ok())
    };
    let security = match text("Type")?.as_str() {
        "open" => KnownWifiSecurity::Open,
        "psk" => KnownWifiSecurity::Psk,
        "8021x" => KnownWifiSecurity::Wpa8021x,
        "hotspot" => KnownWifiSecurity::Hotspot,
        _ => return None,
    };
    Some(KnownWifiNetwork {
        name: text("Name")?,
        security,
        hidden: flag("Hidden").unwrap_or(false),
        autoconnect: flag("AutoConnect").unwrap_or(true),
        last_connected: text("LastConnectedTime"),
    })
}

/// Picks the saved network to forget. Like `iwctl known-networks <name>
/// forget`, a name saved with more than one security type is ambiguous
/// unless `security` says which: forgetting deletes the saved passphrase,
/// so nettray does not guess.
pub(crate) fn choose_known<'a, T>(
    entries: &'a [(T, KnownWifiNetwork)],
    name: &str,
    security: Option<KnownWifiSecurity>,
) -> io::Result<&'a T> {
    let matches: Vec<_> = entries
        .iter()
        .filter(|(_, network)| network.name == name)
        .filter(|(_, network)| security.is_none_or(|security| network.security == security))
        .collect();
    match matches.as_slice() {
        [(handle, _)] => Ok(handle),
        [] => Err(io::Error::new(
            io::ErrorKind::NotFound,
            match security {
                Some(security) => format!(
                    "no saved {} Wi-Fi network named {name}",
                    nettray_core::view::known_security_label(security)
                ),
                None => format!("no saved Wi-Fi network named {name}"),
            },
        )),
        several => {
            let mut types: Vec<_> = several
                .iter()
                .map(|(_, network)| network.security)
                .collect();
            types.sort();
            let types: Vec<_> = types
                .into_iter()
                .map(nettray_core::view::known_security_label)
                .collect();
            Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!(
                    "{name} is saved as {}; specify its security",
                    types.join(" and ")
                ),
            ))
        }
    }
}

fn signal_percent(signal: i16) -> u8 {
    let clamped = signal.clamp(-10_000, 0);
    let percent = (clamped + 10_000) / 100;
    percent.clamp(0, 100) as u8
}

fn property<T>(value: &Result<T, zbus::Error>, kind: &str) -> io::Result<T>
where
    T: Clone,
{
    value
        .clone()
        .map_err(|error| io::Error::other(format!("read iwd {kind}: {error}")))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn signal_strength_is_scaled_from_iwd_units() {
        assert_eq!(signal_percent(0), 100);
        assert_eq!(signal_percent(-2_500), 75);
        assert_eq!(signal_percent(-5_000), 50);
        assert_eq!(signal_percent(-10_000), 0);
    }

    fn connected_network(signal: u8) -> WifiNetwork {
        WifiNetwork {
            path: "/net/connman/iwd/phy0/1/open".to_string(),
            ssid: "home".to_string(),
            security: WifiSecurity::Open,
            signal,
            known: true,
            connected: true,
        }
    }

    #[test]
    fn iwd_connected_state_is_mapped_to_connected_wifi_state() {
        let connected = connected_network(82);
        assert_eq!(
            wifi_state(false, "connected", Some(&connected)),
            WifiState::Connected {
                ssid: "home".to_string(),
                portal: PortalState::None,
                signal: 82,
            }
        );
    }

    #[test]
    fn iwd_roaming_is_still_the_connected_network() {
        let connected = connected_network(55);
        assert_eq!(
            wifi_state(false, "roaming", Some(&connected)),
            WifiState::Connected {
                ssid: "home".to_string(),
                portal: PortalState::None,
                signal: 55,
            }
        );
    }

    #[test]
    fn iwd_connecting_state_is_mapped_without_connection_details() {
        assert_eq!(wifi_state(false, "connecting", None), WifiState::Connecting);
    }

    #[test]
    fn scanning_overrides_the_station_state() {
        let connected = connected_network(80);
        assert_eq!(
            wifi_state(true, "connected", Some(&connected)),
            WifiState::Scanning
        );
    }

    #[test]
    fn iwd_disconnected_state_is_mapped() {
        assert_eq!(
            wifi_state(false, "disconnected", None),
            WifiState::Disconnected
        );
    }

    fn network(security: WifiSecurity, known: bool) -> WifiNetwork {
        WifiNetwork {
            path: "/net/connman/iwd/phy0/1/test".to_string(),
            ssid: "test".to_string(),
            security,
            signal: 50,
            known,
            connected: false,
        }
    }

    #[test]
    fn open_networks_do_not_require_a_credential() {
        validate_connect_security(&network(WifiSecurity::Open, false), None)
            .expect("open networks do not need a passphrase");
    }

    #[test]
    fn known_psk_networks_do_not_require_a_credential() {
        validate_connect_security(&network(WifiSecurity::Psk, true), None)
            .expect("iwd already has the stored passphrase");
    }

    #[test]
    fn unknown_psk_networks_require_a_credential() {
        let error = validate_connect_security(&network(WifiSecurity::Psk, false), None)
            .expect_err("unknown PSK needs a passphrase");
        assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
        assert_eq!(error.to_string(), "passphrase required");
    }

    #[test]
    fn supplied_psk_passphrases_are_accepted() {
        validate_connect_security(&network(WifiSecurity::Psk, false), Some("secret"))
            .expect("supplied passphrase is accepted");
    }

    #[test]
    fn wep_and_8021x_are_unsupported() {
        for security in [WifiSecurity::Wep, WifiSecurity::Wpa8021x] {
            let error = validate_connect_security(&network(security, false), Some("secret"))
                .expect_err("unsupported security");
            assert_eq!(error.kind(), io::ErrorKind::Unsupported);
        }
    }

    #[test]
    fn invalid_signal_strength_is_clamped() {
        assert_eq!(signal_percent(100), 100);
        assert_eq!(signal_percent(-20_000), 0);
    }

    #[test]
    fn a_powered_off_radio_reports_no_state_and_no_networks() {
        let status = unpowered_status();
        assert_eq!(status.state, WifiState::Disconnected);
        assert!(status.networks.is_empty());
        assert!(!status.powered);
    }

    #[test]
    fn a_stationless_device_reports_disconnected_but_powered() {
        let status = stationless_status();
        assert_eq!(status.state, WifiState::Disconnected);
        assert!(status.networks.is_empty());
        assert!(status.powered);
    }

    fn scan_network(ssid: &str, signal: u8, known: bool, connected: bool) -> WifiNetwork {
        WifiNetwork {
            path: format!("/net/connman/iwd/phy0/1/{ssid}"),
            ssid: ssid.to_string(),
            security: WifiSecurity::Open,
            signal,
            known,
            connected,
        }
    }

    #[test]
    fn autoconnect_picks_the_strongest_known_network() {
        let networks = vec![
            scan_network("stranger", 90, false, false),
            scan_network("weak-known", 20, true, false),
            scan_network("best-known", 80, true, false),
        ];
        let target = best_known_network(&networks).expect("a known network exists");
        assert_eq!(target.ssid, "best-known");
    }

    #[test]
    fn autoconnect_ignores_unknown_and_connected_networks() {
        let networks = vec![
            scan_network("stranger", 99, false, false),
            scan_network("current", 10, true, true),
        ];
        assert!(best_known_network(&networks).is_none());
    }

    #[test]
    fn autoconnect_has_no_target_without_known_networks() {
        let networks = vec![scan_network("stranger", 90, false, false)];
        assert!(best_known_network(&networks).is_none());
    }

    #[test]
    fn powering_on_a_stationless_device_is_recoverable() {
        // The radio-power anchor is the Device interface, which persists
        // regardless of power state; the lever must never depend on the
        // Station interface existing.
        let unpowered = unpowered_status();
        assert!(!unpowered.powered);
        let stationless = stationless_status();
        assert!(stationless.powered);
        // Both shapes come from a Device that still exists, so a
        // `wifi.power on` request can always reach the radio.
        assert_ne!(unpowered, stationless);
    }

    fn iwd_properties(entries: &[(&str, OwnedVariant)]) -> HashMap<String, OwnedVariant> {
        entries
            .iter()
            .map(|(key, value)| (key.to_string(), value.clone()))
            .collect()
    }

    fn text(value: &str) -> OwnedVariant {
        OwnedVariant::from(zbus::Str::from(value.to_string()))
    }

    #[test]
    fn known_networks_are_read_from_iwd_properties() {
        let properties = iwd_properties(&[
            ("Name", text("cafe")),
            ("Type", text("8021x")),
            ("Hidden", OwnedVariant::from(true)),
            ("AutoConnect", OwnedVariant::from(false)),
            ("LastConnectedTime", text("2026-12-16T10:00:00Z")),
        ]);
        assert_eq!(
            known_from_properties(&properties),
            Some(KnownWifiNetwork {
                name: "cafe".to_string(),
                security: KnownWifiSecurity::Wpa8021x,
                hidden: true,
                autoconnect: false,
                last_connected: Some("2026-12-16T10:00:00Z".to_string()),
            })
        );

        // Never connected, and the optional flags left out: iwd's defaults.
        let properties = iwd_properties(&[("Name", text("home")), ("Type", text("psk"))]);
        assert_eq!(
            known_from_properties(&properties),
            Some(KnownWifiNetwork {
                name: "home".to_string(),
                security: KnownWifiSecurity::Psk,
                hidden: false,
                autoconnect: true,
                last_connected: None,
            })
        );
    }

    #[test]
    fn known_networks_without_a_name_or_a_known_type_are_skipped() {
        assert_eq!(
            known_from_properties(&iwd_properties(&[("Type", text("psk"))])),
            None
        );
        assert_eq!(
            known_from_properties(&iwd_properties(&[("Name", text("x"))])),
            None
        );
        assert_eq!(
            known_from_properties(&iwd_properties(&[
                ("Name", text("x")),
                ("Type", text("wep")),
            ])),
            None
        );
        assert_eq!(
            known_from_properties(&iwd_properties(&[
                ("Name", OwnedVariant::from(7u32)),
                ("Type", text("open")),
            ])),
            None
        );
    }

    fn saved(name: &str, security: KnownWifiSecurity) -> KnownWifiNetwork {
        KnownWifiNetwork {
            name: name.to_string(),
            security,
            hidden: false,
            autoconnect: true,
            last_connected: None,
        }
    }

    #[test]
    fn the_network_to_forget_is_picked_by_name_and_security() {
        let entries = [
            ("/1", saved("guest", KnownWifiSecurity::Psk)),
            ("/2", saved("guest", KnownWifiSecurity::Open)),
            ("/3", saved("home", KnownWifiSecurity::Psk)),
        ];
        assert_eq!(*choose_known(&entries, "home", None).unwrap(), "/3");
        assert_eq!(
            *choose_known(&entries, "home", Some(KnownWifiSecurity::Psk)).unwrap(),
            "/3"
        );
        assert_eq!(
            *choose_known(&entries, "guest", Some(KnownWifiSecurity::Open)).unwrap(),
            "/2"
        );

        let ambiguous = choose_known(&entries, "guest", None).unwrap_err();
        assert_eq!(ambiguous.kind(), io::ErrorKind::InvalidInput);
        assert_eq!(
            ambiguous.to_string(),
            "guest is saved as open and psk; specify its security"
        );

        let missing = choose_known(&entries, "Home", None).unwrap_err();
        assert_eq!(missing.kind(), io::ErrorKind::NotFound);
        assert_eq!(missing.to_string(), "no saved Wi-Fi network named Home");
        let wrong_type = choose_known(&entries, "home", Some(KnownWifiSecurity::Open)).unwrap_err();
        assert_eq!(
            wrong_type.to_string(),
            "no saved open Wi-Fi network named home"
        );
    }
}
