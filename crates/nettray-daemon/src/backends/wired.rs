// SPDX-License-Identifier: MIT
use std::io;
use std::num::NonZeroUsize;
use std::path::Path;

use futures_util::StreamExt;
use netlink_packet_route::link::{LinkFlags, LinkMessage};
use nettray_core::config::WiredConfig;
use nettray_core::types::{WiredInterface, WiredState};
use rtnetlink::{Handle, new_connection};
use tokio::sync::mpsc;
use zbus::message::Type;
use zbus::{Connection, MatchRule, MessageStream, OwnedObjectPath};

const NETWORKD_SERVICE: &str = "org.freedesktop.network1";
const SYS_CLASS_NET: &str = "/sys/class/net";

#[zbus::proxy(
    interface = "org.freedesktop.network1.Manager",
    default_service = "org.freedesktop.network1",
    default_path = "/org/freedesktop/network1"
)]
trait NetworkdManager {
    fn list_links(&self) -> zbus::Result<Vec<(i32, String, OwnedObjectPath)>>;
}

#[zbus::proxy(
    interface = "org.freedesktop.network1.Link",
    default_service = "org.freedesktop.network1"
)]
trait NetworkdLink {
    #[zbus(property)]
    fn operational_state(&self) -> zbus::Result<String>;

    #[zbus(property)]
    fn carrier_state(&self) -> zbus::Result<String>;

    #[zbus(property)]
    fn online_state(&self) -> zbus::Result<String>;

    #[zbus(property)]
    fn administrative_state(&self) -> zbus::Result<String>;
}

pub struct WiredBackend {
    connection: Connection,
    handle: Handle,
    interfaces: Vec<String>,
}

/// Wired control surface, so the daemon can be built with fake
/// implementations in tests (see `integration_tests`).
#[async_trait::async_trait]
pub trait WiredControl: Send + Sync {
    async fn get_state(&self) -> io::Result<WiredState>;
    async fn toggle_interface(&self, name: &str, enabled: bool) -> io::Result<()>;
    async fn spawn_property_monitor(&self, events: mpsc::UnboundedSender<()>) -> io::Result<()>;
}

#[async_trait::async_trait]
impl WiredControl for WiredBackend {
    async fn get_state(&self) -> io::Result<WiredState> {
        WiredBackend::get_state_async(self).await
    }

    async fn toggle_interface(&self, name: &str, enabled: bool) -> io::Result<()> {
        WiredBackend::toggle_interface(self, name, enabled).await
    }

    async fn spawn_property_monitor(&self, events: mpsc::UnboundedSender<()>) -> io::Result<()> {
        WiredBackend::spawn_property_monitor(self, events).await
    }
}

impl WiredBackend {
    pub async fn new(wired: &WiredConfig) -> io::Result<Self> {
        let connection = Connection::system()
            .await
            .map_err(|error| io::Error::other(format!("connect to system D-Bus: {error}")))?;
        let (netlink_connection, handle, _) =
            new_connection().map_err(|error| io::Error::other(format!("open netlink: {error}")))?;
        tokio::spawn(netlink_connection);

        Ok(Self {
            connection,
            handle,
            interfaces: wired.interfaces.clone(),
        })
    }

    pub async fn get_state_async(&self) -> io::Result<WiredState> {
        let links = self.list_links().await?;
        let mut interfaces = Vec::new();

        for (index, name, path) in links {
            if !should_track_link(index, &name, Path::new(SYS_CLASS_NET), &self.interfaces) {
                continue;
            }

            let proxy = NetworkdLinkProxy::builder(&self.connection)
                .path(path.as_str())
                .cache_properties(zbus::proxy::CacheProperties::No)
                .build()
                .await
                .map_err(|error| io::Error::other(format!("open networkd link: {error}")))?;

            let operational_state = property(&proxy.operational_state().await, "operational")?;
            let carrier_state = property(&proxy.carrier_state().await, "carrier")?;
            let online_state = property(&proxy.online_state().await, "online")?;
            let administrative_state =
                property(&proxy.administrative_state().await, "administrative")?;
            let online = online_state == "online";

            interfaces.push(wired_interface(
                index,
                &name,
                operational_state,
                carrier_state,
                online_state,
                administrative_state,
                online,
            ));
        }

        interfaces.sort_by(|left, right| {
            left.name
                .cmp(&right.name)
                .then_with(|| left.index.cmp(&right.index))
        });

        Ok(WiredState { interfaces })
    }

    pub async fn toggle_interface(&self, name: &str, enabled: bool) -> io::Result<()> {
        validate_administration_target(name, Path::new(SYS_CLASS_NET), &self.interfaces)?;

        let link = self
            .list_links()
            .await?
            .into_iter()
            .find(|(_, link_name, _)| link_name == name)
            .ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::NotFound,
                    format!("networkd does not manage interface {name}"),
                )
            })?;

        let mut message = LinkMessage::default();
        message.header.index = u32::try_from(link.0).unwrap_or(u32::MAX);
        message.header.change_mask = LinkFlags::Up;
        message.header.flags = if enabled {
            LinkFlags::Up
        } else {
            LinkFlags::empty()
        };

        self.handle
            .link()
            .set(message)
            .execute()
            .await
            .map_err(|error| io::Error::other(format!("set interface {name}: {error}")))
    }

    /// Watches networkd's `PropertiesChanged` signals and emits a coalescing
    /// event for the daemon. This catches per-link state changes without
    /// creating one proxy stream per link.
    pub async fn spawn_property_monitor(
        &self,
        events: mpsc::UnboundedSender<()>,
    ) -> io::Result<()> {
        let rule = MatchRule::builder()
            .msg_type(Type::Signal)
            .sender(NETWORKD_SERVICE)
            .interface("org.freedesktop.DBus.Properties")
            .member("PropertiesChanged")
            .build()
            .map_err(|error| io::Error::other(format!("build networkd match rule: {error}")))?;
        let mut messages =
            MessageStream::for_match_rule(rule, &self.connection, NonZeroUsize::new(64))
                .await
                .map_err(|error| io::Error::other(format!("watch networkd properties: {error}")))?;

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

    async fn list_links(&self) -> io::Result<Vec<(i32, String, OwnedObjectPath)>> {
        let manager = NetworkdManagerProxy::new(&self.connection)
            .await
            .map_err(|error| io::Error::other(format!("connect to networkd: {error}")))?;
        manager
            .list_links()
            .await
            .map_err(|error| io::Error::other(format!("list networkd links: {error}")))
    }
}

fn wired_interface(
    index: i32,
    name: &str,
    operational_state: String,
    carrier_state: String,
    online_state: String,
    administrative_state: String,
    online: bool,
) -> WiredInterface {
    WiredInterface {
        index: u32::try_from(index).unwrap_or(u32::MAX),
        name: name.to_string(),
        operational_state,
        carrier_state,
        online_state,
        administrative_state,
        online,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WiredLinkKind {
    Physical,
    Wireless,
    Bridge,
    Bonding,
    TunTap,
    Virtual,
}

fn classify_link(name: &str, sysfs_root: &Path) -> WiredLinkKind {
    let link = sysfs_root.join(name);

    if link.join("wireless").exists() {
        WiredLinkKind::Wireless
    } else if link.join("bridge").exists() {
        WiredLinkKind::Bridge
    } else if link.join("bonding").exists() {
        WiredLinkKind::Bonding
    } else if link.join("tun_flags").exists() {
        WiredLinkKind::TunTap
    } else if link.join("device").exists() {
        WiredLinkKind::Physical
    } else {
        WiredLinkKind::Virtual
    }
}

fn should_track_link(index: i32, name: &str, sysfs_root: &Path, wired: &[String]) -> bool {
    if index <= 1 || name == "lo" {
        return false;
    }

    if !wired.is_empty() {
        return wired.iter().any(|configured| configured == name);
    }

    matches!(classify_link(name, sysfs_root), WiredLinkKind::Physical)
}

fn validate_administration_target(
    name: &str,
    sysfs_root: &Path,
    wired: &[String],
) -> io::Result<()> {
    if name == "lo" {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "loopback cannot be toggled",
        ));
    }

    if !wired.is_empty() {
        return if wired.iter().any(|configured| configured == name) {
            Ok(())
        } else {
            Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("{name} is not configured for wired administration"),
            ))
        };
    }

    match classify_link(name, sysfs_root) {
        WiredLinkKind::Physical => Ok(()),
        WiredLinkKind::Wireless => Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("{name} is a WLAN interface, not wired"),
        )),
        WiredLinkKind::Bridge => Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("{name} is a bridge, not wired"),
        )),
        WiredLinkKind::Bonding => Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("{name} is a bonding interface, not wired"),
        )),
        WiredLinkKind::TunTap => Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("{name} is a TUN/TAP interface, not wired"),
        )),
        WiredLinkKind::Virtual => Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("{name} is not a physical wired interface"),
        )),
    }
}

fn property<T>(value: &Result<T, zbus::Error>, kind: &str) -> io::Result<T>
where
    T: Clone,
{
    value
        .clone()
        .map_err(|error| io::Error::other(format!("read {kind} state: {error}")))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};

    struct TempSysfs(PathBuf);

    impl TempSysfs {
        fn new(tag: &str) -> Self {
            static NEXT: AtomicU64 = AtomicU64::new(0);
            let unique = NEXT.fetch_add(1, Ordering::Relaxed);
            let root = std::env::temp_dir().join(format!(
                "nettray-wired-sysfs-{}-{tag}-{unique}",
                std::process::id()
            ));
            fs::create_dir_all(&root).expect("create temporary sysfs root");
            Self(root)
        }

        fn link(&self, name: &str) -> PathBuf {
            self.0.join(name)
        }

        fn physical(&self, name: &str) {
            fs::create_dir_all(self.link(name).join("device")).expect("create physical link");
        }

        fn marker(&self, name: &str, marker: &str) {
            fs::create_dir_all(self.link(name).join(marker)).expect("create link marker");
        }
    }

    impl Drop for TempSysfs {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn wired_interface_tracks_networkd_states() {
        let interface = wired_interface(
            17,
            "eth0",
            "routable".to_string(),
            "carrier".to_string(),
            "online".to_string(),
            "configured".to_string(),
            true,
        );

        assert_eq!(interface.index, 17);
        assert_eq!(interface.name, "eth0");
        assert!(interface.online);
    }

    #[test]
    fn physical_links_are_tracked_by_default() {
        let sysfs = TempSysfs::new("physical");
        sysfs.physical("eth0");
        sysfs.physical("enp3s0");

        assert!(should_track_link(17, "eth0", &sysfs.0, &[]));
        assert!(should_track_link(42, "enp3s0", &sysfs.0, &[]));
    }

    #[test]
    fn loopback_is_not_tracked() {
        let sysfs = TempSysfs::new("loopback");
        assert!(!should_track_link(1, "lo", &sysfs.0, &[]));
        assert!(!should_track_link(17, "lo", &sysfs.0, &[]));
    }

    #[test]
    fn wlan_links_are_not_tracked_as_wired() {
        let sysfs = TempSysfs::new("wlan");
        sysfs.physical("wlan0");
        sysfs.marker("wlan0", "wireless");
        sysfs.physical("eth0");

        assert!(!should_track_link(17, "wlan0", &sysfs.0, &[]));
        assert!(should_track_link(18, "eth0", &sysfs.0, &[]));
    }

    #[test]
    fn bridges_bonds_and_tunnels_are_not_tracked() {
        let sysfs = TempSysfs::new("virtual");
        sysfs.marker("lxdbr0", "bridge");
        sysfs.marker("bond0", "bonding");
        sysfs.marker("wg0", "tun_flags");

        assert!(!should_track_link(6, "lxdbr0", &sysfs.0, &[]));
        assert!(!should_track_link(7, "bond0", &sysfs.0, &[]));
        assert!(!should_track_link(8, "wg0", &sysfs.0, &[]));
    }

    #[test]
    fn virtual_links_are_not_tracked_by_default() {
        let sysfs = TempSysfs::new("virtual-no-device");
        sysfs.link("veth5fa4d305");

        assert!(!should_track_link(10, "veth5fa4d305", &sysfs.0, &[]));
    }

    #[test]
    fn explicit_interfaces_are_used_exactly() {
        let sysfs = TempSysfs::new("explicit-list");
        sysfs.link("lxdbr0");
        sysfs.marker("lxdbr0", "bridge");
        sysfs.physical("eth0");
        let wired = ["lxdbr0".to_string()];

        assert!(should_track_link(6, "lxdbr0", &sysfs.0, &wired));
        assert!(!should_track_link(3, "eth0", &sysfs.0, &wired));
    }

    #[test]
    fn loopback_cannot_be_toggled() {
        let sysfs = TempSysfs::new("toggle-loopback");
        let error =
            validate_administration_target("lo", &sysfs.0, &[]).expect_err("loopback is protected");
        assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
    }

    #[test]
    fn wlan_cannot_be_toggled_as_wired() {
        let sysfs = TempSysfs::new("toggle-wlan");
        sysfs.physical("wlan0");
        sysfs.marker("wlan0", "wireless");

        let error = validate_administration_target("wlan0", &sysfs.0, &[])
            .expect_err("WLAN is not a wired target");
        assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
        assert_eq!(error.to_string(), "wlan0 is a WLAN interface, not wired");
    }

    #[test]
    fn virtual_links_cannot_be_toggled_by_default() {
        let sysfs = TempSysfs::new("toggle-virtual");
        sysfs.marker("lxdbr0", "bridge");
        sysfs.link("veth5fa4d305");

        let bridge_error = validate_administration_target("lxdbr0", &sysfs.0, &[])
            .expect_err("bridge is not wired");
        assert_eq!(bridge_error.kind(), io::ErrorKind::InvalidInput);
        assert_eq!(bridge_error.to_string(), "lxdbr0 is a bridge, not wired");

        let veth_error = validate_administration_target("veth5fa4d305", &sysfs.0, &[])
            .expect_err("veth is not wired");
        assert_eq!(veth_error.kind(), io::ErrorKind::InvalidInput);
        assert_eq!(
            veth_error.to_string(),
            "veth5fa4d305 is not a physical wired interface"
        );
    }

    #[test]
    fn physical_links_can_be_toggled() {
        let sysfs = TempSysfs::new("toggle-physical");
        sysfs.physical("eth0");
        validate_administration_target("eth0", &sysfs.0, &[])
            .expect("physical interface is allowed");
    }

    #[test]
    fn explicit_interfaces_are_allowed_even_when_virtual() {
        let sysfs = TempSysfs::new("toggle-explicit");
        sysfs.marker("lxdbr0", "bridge");
        sysfs.physical("eth0");
        let wired = ["lxdbr0".to_string()];

        validate_administration_target("lxdbr0", &sysfs.0, &wired)
            .expect("explicitly configured virtual interface is allowed");
        let error = validate_administration_target("eth0", &sysfs.0, &wired)
            .expect_err("unlisted interface is rejected");
        assert_eq!(
            error.to_string(),
            "eth0 is not configured for wired administration"
        );
    }
}
