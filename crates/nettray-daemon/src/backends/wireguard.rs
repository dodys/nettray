// SPDX-License-Identifier: MIT
use std::io;
use std::path::Path;

use async_trait::async_trait;
use defguard_wireguard_rs::{
    InterfaceConfiguration, WGApi, WireguardInterfaceApi, dns::DnsConfig, key::Key,
    net::IpAddrMask, peer::Peer,
};
use nettray_core::ifname;
use nettray_core::types::{VpnKind, VpnState};
use nettray_core::wg_config::{WgProfile, load as load_profile};
use tokio::sync::mpsc;

use super::vpn::VpnBackend;

/// Interface name used when a profile name has no usable characters.
const WG_FALLBACK_IFNAME: &str = "nettray-wg";

#[derive(Clone)]
pub struct WireguardBackend {
    config_dir: String,
}

impl WireguardBackend {
    pub fn new(config_dir: impl Into<String>) -> Self {
        Self {
            config_dir: config_dir.into(),
        }
    }
}

/// Builds netlink peers from a parsed profile.
///
/// No system calls happen here except endpoint resolution, so profiles with
/// literal-IP endpoints (and invalid keys) can be unit-tested directly.
fn build_peers(profile: &WgProfile) -> io::Result<Vec<Peer>> {
    let mut peers = Vec::with_capacity(profile.peers.len());
    for peer in &profile.peers {
        let public_key: Key = peer.public_key.parse().map_err(|_| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!(
                    "invalid WireGuard profile {}: bad PublicKey in [Peer]",
                    profile.name
                ),
            )
        })?;
        let mut netlink_peer = Peer::new(public_key);

        if let Some(preshared_key) = &peer.preshared_key {
            netlink_peer.preshared_key = Some(preshared_key.parse().map_err(|_| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!(
                        "invalid WireGuard profile {}: bad PresharedKey in [Peer]",
                        profile.name
                    ),
                )
            })?);
        }
        if let Some(endpoint) = &peer.endpoint {
            netlink_peer
                .set_endpoint(endpoint)
                .map_err(|error| io::Error::other(format!("resolve peer endpoint: {error}")))?;
        }
        netlink_peer.persistent_keepalive_interval = peer.persistent_keepalive;
        netlink_peer.allowed_ips = peer
            .allowed_ips
            .iter()
            .map(|ip| parse_addr_mask(ip, &profile.name))
            .collect::<io::Result<Vec<_>>>()?;

        peers.push(netlink_peer);
    }
    Ok(peers)
}

/// Splits a profile's DNS= entries into nameservers (IPs) and search
/// domains, matching wg-quick's interpretation order.
fn split_dns_entries(entries: &[String]) -> (Vec<std::net::IpAddr>, Vec<String>) {
    let mut servers = Vec::new();
    let mut search_domains = Vec::new();
    for entry in entries {
        match entry.parse::<std::net::IpAddr>() {
            Ok(ip) => servers.push(ip),
            Err(_) => search_domains.push(entry.clone()),
        }
    }
    (servers, search_domains)
}

fn parse_addr_mask(value: &str, profile: &str) -> io::Result<IpAddrMask> {
    value.parse().map_err(|_| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("invalid WireGuard profile {profile}: bad address or allowed IP: {value}"),
        )
    })
}

fn bring_up_blocking(config_dir: &str, profile: &str) -> io::Result<()> {
    let wg = load_profile(config_dir, profile)?;
    let ifname = ifname::interface_name(profile, WG_FALLBACK_IFNAME);
    let mut api = WGApi::<defguard_wireguard_rs::Kernel>::new(ifname.clone())
        .map_err(wg_api_error("open WireGuard interface"))?;

    if api
        .read_interface_data()
        .map_err(wg_api_error("read WireGuard interface"))
        .is_ok()
    {
        // Idempotent: already up.
        return Ok(());
    }
    api.create_interface()
        .map_err(wg_api_error("create WireGuard interface"))?;

    let addresses = wg
        .addresses
        .iter()
        .map(|address| parse_addr_mask(address, profile))
        .collect::<io::Result<Vec<_>>>()?;
    let peers = build_peers(&wg)?;

    let config = InterfaceConfiguration {
        name: ifname,
        prvkey: wg.private_key.clone(),
        addresses,
        port: wg.listen_port.unwrap_or(0),
        peers: peers.clone(),
        mtu: wg.mtu,
        fwmark: wg.fwmark,
    };
    api.configure_interface(&config)
        .map_err(wg_api_error("configure WireGuard interface"))?;
    api.configure_peer_routing(&peers)
        .map_err(wg_api_error("configure WireGuard routing"))?;

    // wg-quick parity: a DNS= line routes resolution through the tunnel.
    // Entries are nameservers (IPs) or search domains, in that order.
    if !wg.dns.is_empty() {
        let (servers, search_domains) = split_dns_entries(&wg.dns);
        if servers.is_empty() {
            log::warn!("WireGuard profile {profile} sets DNS= without any nameserver; ignoring it");
        } else {
            let search: Vec<&str> = search_domains.iter().map(String::as_str).collect();
            let dns_config = if search_domains.is_empty() {
                // No search domains: wg-quick semantics — resolve everything
                // through the tunnel's servers.
                DnsConfig::full_tunnel(&servers)
            } else {
                DnsConfig::from_legacy(&servers, &search)
            };
            api.set_dns(&dns_config)
                .map_err(wg_api_error("set tunnel DNS"))?;
        }
    }
    Ok(())
}

fn bring_down_blocking(config_dir: &str, profile: &str) -> io::Result<()> {
    // The profile file must exist for `down` to make sense.
    let wg = load_profile(config_dir, profile)?;
    let ifname = ifname::interface_name(profile, WG_FALLBACK_IFNAME);
    let api = WGApi::<defguard_wireguard_rs::Kernel>::new(ifname)
        .map_err(wg_api_error("open WireGuard interface"))?;

    // Best-effort cleanup of endpoint routes before the interface goes away.
    for endpoint in wg.peers.iter().filter_map(|peer| peer.endpoint.as_ref()) {
        let _ = api.remove_endpoint_routing(endpoint);
    }
    api.remove_interface()
        .map_err(wg_api_error("remove WireGuard interface"))
}

fn status_blocking(config_dir: &str) -> io::Result<Vec<VpnState>> {
    let Some(entries) = std::fs::read_dir(config_dir)
        .ok()
        .map(collect_profile_names)
    else {
        return Ok(Vec::new());
    };

    let mut states = Vec::new();
    for profile in entries? {
        let ifname = ifname::interface_name(&profile, WG_FALLBACK_IFNAME);
        let api = WGApi::<defguard_wireguard_rs::Kernel>::new(ifname);
        let up = matches!(api, Ok(api) if api.read_interface_data().is_ok());
        states.push(if up {
            VpnState::Up {
                profile: profile.clone(),
                kind: VpnKind::WireGuard,
            }
        } else {
            VpnState::Down {
                profile: profile.clone(),
                kind: VpnKind::WireGuard,
            }
        });
    }
    Ok(states)
}

fn collect_profile_names(entries: std::fs::ReadDir) -> io::Result<Vec<String>> {
    let mut profiles = Vec::new();
    for entry in entries {
        let path = entry?.path();
        if path
            .extension()
            .is_some_and(|extension| extension == "conf")
            && let Some(stem) = Path::new(&path).file_stem().and_then(|stem| stem.to_str())
        {
            profiles.push(stem.to_string());
        }
    }
    profiles.sort();
    Ok(profiles)
}

fn wg_api_error(
    what: &'static str,
) -> impl Fn(defguard_wireguard_rs::error::WireguardInterfaceError) -> io::Error {
    move |error| io::Error::other(format!("{what}: {error}"))
}

async fn blocking<T: Send + 'static>(
    operation: impl FnOnce() -> io::Result<T> + Send + 'static,
) -> io::Result<T> {
    tokio::task::spawn_blocking(operation)
        .await
        .map_err(|error| io::Error::other(format!("WireGuard task join: {error}")))?
}

#[async_trait]
impl VpnBackend for WireguardBackend {
    fn kind(&self) -> VpnKind {
        VpnKind::WireGuard
    }

    async fn profiles(&self) -> io::Result<Vec<String>> {
        match std::fs::read_dir(&self.config_dir) {
            Ok(entries) => collect_profile_names(entries),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(Vec::new()),
            Err(error) => Err(error),
        }
    }

    async fn status(&self) -> io::Result<Vec<VpnState>> {
        let config_dir = self.config_dir.clone();
        blocking(move || status_blocking(&config_dir)).await
    }

    async fn up(
        &self,
        profile: &str,
        _credentials: Option<&super::vpn::VpnCredentials>,
    ) -> io::Result<VpnState> {
        let config_dir = self.config_dir.clone();
        let profile = profile.to_string();
        let profile_name = profile.clone();
        blocking(move || bring_up_blocking(&config_dir, &profile)).await?;
        Ok(VpnState::Up {
            profile: profile_name,
            kind: VpnKind::WireGuard,
        })
    }

    async fn down(&self, profile: &str) -> io::Result<VpnState> {
        let config_dir = self.config_dir.clone();
        let profile = profile.to_string();
        let profile_name = profile.clone();
        blocking(move || bring_down_blocking(&config_dir, &profile)).await?;
        Ok(VpnState::Down {
            profile: profile_name,
            kind: VpnKind::WireGuard,
        })
    }

    async fn spawn_state_monitor(&self, _events: mpsc::UnboundedSender<()>) -> io::Result<()> {
        // WireGuard has no process to watch: interfaces change only through
        // nettray (or wg-quick, whose lifecycle we don't track).
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const KEY: &str = "KibNnuF++lnKCDUQWKthVhLR/+WXraszAe9EYoO2aBE=";

    fn profile(peers: Vec<nettray_core::wg_config::WgPeer>) -> WgProfile {
        WgProfile {
            name: "test".to_string(),
            private_key: "AAECAwQFBgcICQoLDA0OD/Dh0sO0pZaHeGlaSzwtHg8=".to_string(),
            addresses: vec!["10.6.0.30/24".to_string()],
            peers,
            ..Default::default()
        }
    }

    fn peer(public_key: &str) -> nettray_core::wg_config::WgPeer {
        nettray_core::wg_config::WgPeer {
            public_key: public_key.to_string(),
            ..Default::default()
        }
    }

    #[test]
    fn peers_are_built_with_keys_endpoints_and_allowed_ips() {
        let wg = profile(vec![nettray_core::wg_config::WgPeer {
            public_key: KEY.to_string(),
            preshared_key: Some("AAECAwQFBgcICQoLDA0OD/Dh0sO0pZaHeGlaSzwtHg8=".to_string()),
            allowed_ips: vec!["0.0.0.0/0".to_string(), "::/0".to_string()],
            endpoint: Some("192.0.2.1:51820".to_string()),
            persistent_keepalive: Some(25),
        }]);

        let peers = build_peers(&wg).expect("valid peers");
        assert_eq!(peers.len(), 1);
        assert_eq!(peers[0].endpoint, "192.0.2.1:51820".parse().ok());
        assert_eq!(peers[0].persistent_keepalive_interval, Some(25));
        assert_eq!(peers[0].allowed_ips.len(), 2);
        assert!(peers[0].preshared_key.is_some());
    }

    #[test]
    fn dns_entries_split_into_servers_and_search_domains() {
        let (servers, search) = split_dns_entries(&[
            "10.2.0.1".to_string(),
            "corp.example.com".to_string(),
            "8.8.8.8".to_string(),
        ]);
        assert_eq!(
            servers,
            vec![
                "10.2.0.1".parse::<std::net::IpAddr>().unwrap(),
                "8.8.8.8".parse().unwrap()
            ]
        );
        assert_eq!(search, vec!["corp.example.com".to_string()]);
    }

    #[test]
    fn bad_peer_keys_are_rejected() {
        let wg = profile(vec![peer("not-a-key")]);
        let error = build_peers(&wg).expect_err("invalid key");
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
        assert!(error.to_string().contains("bad PublicKey"));
    }

    #[test]
    fn bad_allowed_ips_are_rejected() {
        let wg = profile(vec![nettray_core::wg_config::WgPeer {
            public_key: KEY.to_string(),
            allowed_ips: vec!["999.1.2.3/24".to_string()],
            ..Default::default()
        }]);
        let error = build_peers(&wg).expect_err("invalid allowed ip");
        assert!(error.to_string().contains("bad address or allowed IP"));
    }

    #[test]
    fn unresolvable_endpoints_are_rejected() {
        let wg = profile(vec![nettray_core::wg_config::WgPeer {
            public_key: KEY.to_string(),
            endpoint: Some("does-not-exist.invalid:51820".to_string()),
            ..Default::default()
        }]);
        let error = build_peers(&wg).expect_err("unresolvable endpoint");
        assert!(error.to_string().contains("resolve peer endpoint"));
    }

    #[test]
    fn profile_names_cannot_escape_the_config_dir() {
        let backend = WireguardBackend::new("/tmp");
        tokio::runtime::Runtime::new().unwrap().block_on(async {
            for name in ["../secret", "sub/dir", ".hidden", ""] {
                let result = backend.up(name, None).await;
                assert!(result.is_err(), "name must be rejected: {name}");
            }
        });
    }
}
