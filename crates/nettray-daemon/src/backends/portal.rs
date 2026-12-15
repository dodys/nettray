// SPDX-License-Identifier: MIT
//! Captive portal detection on Wi-Fi.
//!
//! iwd only handles association in nettray's setup (networkd does DHCP),
//! so it never learns about portals. The daemon checks itself: an HTTP GET
//! of a known URL through the Wi-Fi interface. The expected status means
//! the network is open; a redirect means a portal, whose `Location` is the
//! sign-in page; any other answer also means a portal, and the check URL
//! itself is then the page to open, since the portal intercepts it.
//!
//! networkd's link description may carry the captive portal API URI the
//! network announces (RFC 8910, `CaptivePortal`). That is the RFC 8908 API,
//! not the sign-in page; nettray does not query it. It is logged as a hint;
//! the HTTP check decides.

use std::io;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::num::NonZeroUsize;
use std::path::{Path, PathBuf};
use std::time::Duration;

use futures_util::StreamExt;
use nettray_core::config::PortalConfig;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpSocket;
use tokio::sync::mpsc;
use zbus::message::Type;
use zbus::{Connection, MatchRule, MessageStream, OwnedObjectPath};

const NETWORKD_SERVICE: &str = "org.freedesktop.network1";
const SYS_CLASS_NET: &str = "/sys/class/net";

/// Limit for connecting, and separately for the whole answer.
const TIMEOUT: Duration = Duration::from_secs(5);

/// The check reads no more than this; the status line and headers fit.
const MAX_RESPONSE: usize = 16 * 1024;

/// Longest sign-in URL the daemon passes on.
pub(crate) const MAX_URL_LEN: usize = 2048;

const AF_INET: i32 = 2;
const AF_INET6: i32 = 10;

#[zbus::proxy(
    interface = "org.freedesktop.resolve1.Manager",
    default_service = "org.freedesktop.resolve1",
    default_path = "/org/freedesktop/resolve1"
)]
trait Resolve {
    fn resolve_hostname(
        &self,
        ifindex: i32,
        name: &str,
        family: i32,
        flags: u64,
    ) -> zbus::Result<(Vec<(i32, i32, Vec<u8>)>, String, u64)>;
}

#[zbus::proxy(
    interface = "org.freedesktop.network1.Manager",
    default_service = "org.freedesktop.network1",
    default_path = "/org/freedesktop/network1"
)]
trait NetworkdManager {
    fn get_link_by_index(&self, ifindex: i32) -> zbus::Result<(String, OwnedObjectPath)>;
}

#[zbus::proxy(
    interface = "org.freedesktop.network1.Link",
    default_service = "org.freedesktop.network1"
)]
trait NetworkdLink {
    fn describe(&self) -> zbus::Result<String>;
}

/// What one check found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ProbeResult {
    /// The check URL answered as expected: no portal.
    Online,
    /// A portal is in the way; the URL is its sign-in page.
    Captive(String),
    /// The check could not run (no address yet, DNS failure, timeout…).
    Unavailable(String),
}

#[async_trait::async_trait]
pub(crate) trait PortalProbe: Send + Sync {
    /// Runs one check on the Wi-Fi interface that is up.
    async fn check(&self) -> ProbeResult;
    /// Sends an event whenever networkd reports a link change, so a check
    /// can run as soon as the Wi-Fi link gets its address.
    async fn spawn_change_monitor(&self, events: mpsc::UnboundedSender<()>) -> io::Result<()>;
}

/// The parts of the check URL the request needs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct CheckUrl {
    pub(crate) url: String,
    pub(crate) host: String,
    pub(crate) port: u16,
    pub(crate) path: String,
}

/// Parses a plain `http://host[:port][/path]` URL. HTTPS is refused on
/// purpose: a portal cannot redirect a TLS connection, so the check would
/// only ever see a certificate error.
pub(crate) fn parse_check_url(url: &str) -> io::Result<CheckUrl> {
    let invalid = |reason: &str| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("portal check_url {url:?}: {reason}"),
        )
    };
    let rest = url
        .strip_prefix("http://")
        .ok_or_else(|| invalid("must start with http://"))?;
    if rest.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return Err(invalid("must not contain spaces or control characters"));
    }
    let (authority, path) = match rest.find('/') {
        Some(slash) => (&rest[..slash], &rest[slash..]),
        None => (rest, "/"),
    };
    let (host, port) = if let Some(bracketed) = authority.strip_prefix('[') {
        let (host, after) = bracketed
            .split_once(']')
            .ok_or_else(|| invalid("unclosed [ in the host"))?;
        let port = match after.strip_prefix(':') {
            Some(port) => Some(port),
            None if after.is_empty() => None,
            None => return Err(invalid("unexpected text after the host")),
        };
        (host, port)
    } else {
        match authority.rsplit_once(':') {
            Some((host, port)) => (host, Some(port)),
            None => (authority, None),
        }
    };
    if host.is_empty() {
        return Err(invalid("has no host"));
    }
    let port = match port {
        Some(port) => port.parse().map_err(|_| invalid("has an invalid port"))?,
        None => 80,
    };
    Ok(CheckUrl {
        url: url.to_string(),
        host: host.to_string(),
        port,
        path: path.to_string(),
    })
}

/// The request line and headers. No cookies, nothing about the machine.
fn request(check: &CheckUrl) -> String {
    let host = if check.host.contains(':') {
        format!("[{}]", check.host)
    } else {
        check.host.clone()
    };
    let host = if check.port == 80 {
        host
    } else {
        format!("{host}:{}", check.port)
    };
    format!(
        "GET {} HTTP/1.1\r\nHost: {host}\r\nUser-Agent: nettray\r\nAccept: */*\r\n\
         Cache-Control: no-cache\r\nConnection: close\r\n\r\n",
        check.path
    )
}

/// The status code and `Location` header of an HTTP response head.
pub(crate) fn parse_response(response: &[u8]) -> Option<(u16, Option<String>)> {
    let text = String::from_utf8_lossy(response);
    let head = text.split("\r\n\r\n").next()?;
    let mut lines = head.split("\r\n");
    let status_line = lines.next()?;
    let mut parts = status_line.split_whitespace();
    if !parts.next()?.starts_with("HTTP/") {
        return None;
    }
    let status = parts.next()?.parse().ok()?;
    let location = lines.find_map(|line| {
        let (name, value) = line.split_once(':')?;
        name.trim()
            .eq_ignore_ascii_case("location")
            .then(|| value.trim().to_string())
    });
    Some((status, location))
}

/// Decides what a response means.
pub(crate) fn verdict(
    status: u16,
    location: Option<&str>,
    check: &CheckUrl,
    expected_status: u16,
) -> ProbeResult {
    if status == expected_status {
        return ProbeResult::Online;
    }
    let redirect = match (status, location) {
        (300..=399, Some(location)) => absolute_url(location, check).filter(|url| usable_url(url)),
        _ => None,
    };
    ProbeResult::Captive(redirect.unwrap_or_else(|| check.url.clone()))
}

/// Turns a `Location` value into an absolute http(s) URL.
fn absolute_url(location: &str, check: &CheckUrl) -> Option<String> {
    let lower = location.to_ascii_lowercase();
    if lower.starts_with("http://") || lower.starts_with("https://") {
        Some(location.to_string())
    } else if location.starts_with("//") {
        Some(format!("http:{location}"))
    } else if location.starts_with('/') {
        let authority = check
            .url
            .strip_prefix("http://")
            .and_then(|rest| rest.split('/').next())
            .unwrap_or(&check.host);
        Some(format!("http://{authority}{location}"))
    } else {
        None
    }
}

/// Whether a URL is safe to hand to clients: http or https, short, and
/// without spaces or control characters.
pub(crate) fn usable_url(url: &str) -> bool {
    let lower = url.to_ascii_lowercase();
    (lower.starts_with("http://") || lower.starts_with("https://"))
        && url.len() <= MAX_URL_LEN
        && !url.chars().any(|c| c.is_whitespace() || c.is_control())
}

/// The first Wi-Fi interface that is up, with its index.
pub(crate) fn wifi_interface(sysfs_root: &Path) -> Option<(String, i32)> {
    let mut names: Vec<String> = std::fs::read_dir(sysfs_root)
        .ok()?
        .flatten()
        .filter_map(|entry| entry.file_name().into_string().ok())
        .collect();
    names.sort();
    names.into_iter().find_map(|name| {
        let link = sysfs_root.join(&name);
        let wireless = link.join("wireless").exists() || link.join("phy80211").exists();
        let up =
            std::fs::read_to_string(link.join("operstate")).is_ok_and(|state| state.trim() == "up");
        let index = std::fs::read_to_string(link.join("ifindex"))
            .ok()?
            .trim()
            .parse()
            .ok()?;
        (wireless && up).then_some((name, index))
    })
}

/// The real check: HTTP over the Wi-Fi interface, names resolved by
/// systemd-resolved on that link.
pub(crate) struct HttpPortalProbe {
    connection: Connection,
    check: CheckUrl,
    expected_status: u16,
    sysfs_root: PathBuf,
}

impl HttpPortalProbe {
    pub(crate) async fn new(config: &PortalConfig) -> io::Result<Self> {
        let check = parse_check_url(&config.check_url)?;
        let connection = Connection::system()
            .await
            .map_err(|error| io::Error::other(format!("connect to the system bus: {error}")))?;
        Ok(Self {
            connection,
            check,
            expected_status: config.expected_status,
            sysfs_root: PathBuf::from(SYS_CLASS_NET),
        })
    }

    /// The captive portal API URI networkd learned from the network
    /// (RFC 8910), if any. Not the sign-in page.
    async fn announced_portal_api(&self, ifindex: i32) -> Option<String> {
        let manager = NetworkdManagerProxy::new(&self.connection).await.ok()?;
        let (_, path) = manager.get_link_by_index(ifindex).await.ok()?;
        let link = NetworkdLinkProxy::builder(&self.connection)
            .path(path)
            .build()
            .await
            .ok()?;
        let description: serde_json::Value =
            serde_json::from_str(&link.describe().await.ok()?).ok()?;
        description
            .get("CaptivePortal")?
            .as_str()
            .map(str::to_string)
    }

    async fn resolve(&self, ifindex: i32) -> io::Result<Vec<IpAddr>> {
        if let Ok(address) = self.check.host.parse::<IpAddr>() {
            return Ok(vec![address]);
        }
        let resolver = ResolveProxy::new(&self.connection)
            .await
            .map_err(|error| io::Error::other(format!("systemd-resolved: {error}")))?;
        let (records, _, _) = resolver
            .resolve_hostname(ifindex, &self.check.host, 0, 0)
            .await
            .map_err(|error| io::Error::other(format!("resolve {}: {error}", self.check.host)))?;
        let mut addresses: Vec<IpAddr> = records
            .into_iter()
            .filter_map(|(_, family, bytes)| match (family, bytes.len()) {
                (AF_INET, 4) => Some(IpAddr::V4(Ipv4Addr::new(
                    bytes[0], bytes[1], bytes[2], bytes[3],
                ))),
                (AF_INET6, 16) => {
                    let octets: [u8; 16] = bytes.try_into().ok()?;
                    Some(IpAddr::V6(Ipv6Addr::from(octets)))
                }
                _ => None,
            })
            .collect();
        // Portals often break IPv6; try IPv4 first.
        addresses.sort_by_key(|address| address.is_ipv6());
        Ok(addresses)
    }

    async fn fetch(&self, interface: &str, address: IpAddr) -> io::Result<Vec<u8>> {
        let socket = match address {
            IpAddr::V4(_) => TcpSocket::new_v4()?,
            IpAddr::V6(_) => TcpSocket::new_v6()?,
        };
        socket.bind_device(Some(interface.as_bytes()))?;
        let mut stream = tokio::time::timeout(
            TIMEOUT,
            socket.connect(SocketAddr::new(address, self.check.port)),
        )
        .await
        .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "connect timed out"))??;

        let exchange = async {
            stream.write_all(request(&self.check).as_bytes()).await?;
            let mut response = Vec::new();
            let mut buffer = [0u8; 4096];
            while response.len() < MAX_RESPONSE {
                let read = stream.read(&mut buffer).await?;
                if read == 0 {
                    break;
                }
                response.extend_from_slice(&buffer[..read]);
                if response.windows(4).any(|window| window == b"\r\n\r\n") {
                    break;
                }
            }
            Ok::<_, io::Error>(response)
        };
        tokio::time::timeout(TIMEOUT, exchange)
            .await
            .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "no answer in time"))?
    }
}

#[async_trait::async_trait]
impl PortalProbe for HttpPortalProbe {
    async fn check(&self) -> ProbeResult {
        let Some((interface, ifindex)) = wifi_interface(&self.sysfs_root) else {
            return ProbeResult::Unavailable("no Wi-Fi interface is up".to_string());
        };
        if let Some(announced) = self.announced_portal_api(ifindex).await {
            log::debug!("{interface}: the network announces a captive portal API at {announced}");
        }

        let addresses = match self.resolve(ifindex).await {
            Ok(addresses) if addresses.is_empty() => {
                return ProbeResult::Unavailable(format!("{} has no address", self.check.host));
            }
            Ok(addresses) => addresses,
            Err(error) => return ProbeResult::Unavailable(error.to_string()),
        };

        let mut last_error = String::new();
        for address in addresses.into_iter().take(2) {
            match self.fetch(&interface, address).await {
                Ok(response) => {
                    return match parse_response(&response) {
                        Some((status, location)) => verdict(
                            status,
                            location.as_deref(),
                            &self.check,
                            self.expected_status,
                        ),
                        None => ProbeResult::Captive(self.check.url.clone()),
                    };
                }
                Err(error) => last_error = format!("{address}: {error}"),
            }
        }
        ProbeResult::Unavailable(last_error)
    }

    async fn spawn_change_monitor(&self, events: mpsc::UnboundedSender<()>) -> io::Result<()> {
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
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mozilla() -> CheckUrl {
        parse_check_url("http://firefox-portal-detection.com/generate_204").unwrap()
    }

    #[test]
    fn check_urls_are_split_into_host_port_and_path() {
        let check = mozilla();
        assert_eq!(check.host, "firefox-portal-detection.com");
        assert_eq!(check.port, 80);
        assert_eq!(check.path, "/generate_204");

        let check = parse_check_url("http://192.0.2.1:8080").unwrap();
        assert_eq!(
            (check.host.as_str(), check.port, check.path.as_str()),
            ("192.0.2.1", 8080, "/")
        );

        let check = parse_check_url("http://[2001:db8::1]:81/x").unwrap();
        assert_eq!(
            (check.host.as_str(), check.port, check.path.as_str()),
            ("2001:db8::1", 81, "/x")
        );
    }

    #[test]
    fn only_plain_http_check_urls_are_accepted() {
        for url in [
            "https://example.test/ok",
            "ftp://example.test/",
            "http://",
            "http://host:port/",
            "http://exa mple.test/",
            "http://[::1/",
        ] {
            assert!(parse_check_url(url).is_err(), "{url} should be refused");
        }
    }

    #[test]
    fn the_request_sends_no_cookies_and_names_nettray() {
        let request = request(&mozilla());
        assert!(request.starts_with("GET /generate_204 HTTP/1.1\r\n"));
        assert!(request.contains("\r\nHost: firefox-portal-detection.com\r\n"));
        assert!(request.contains("\r\nUser-Agent: nettray\r\n"));
        assert!(!request.to_ascii_lowercase().contains("cookie"));
        assert!(request.ends_with("\r\n\r\n"));

        let request = super::request(&parse_check_url("http://[2001:db8::1]:81/x").unwrap());
        assert!(request.contains("\r\nHost: [2001:db8::1]:81\r\n"));
    }

    #[test]
    fn responses_give_their_status_and_location() {
        assert_eq!(
            parse_response(b"HTTP/1.1 204 No Content\r\nContent-Length: 0\r\n\r\n"),
            Some((204, None))
        );
        assert_eq!(
            parse_response(
                b"HTTP/1.0 302 Found\r\nlocation:  http://portal.test/login?x=1 \r\n\r\nbody"
            ),
            Some((302, Some("http://portal.test/login?x=1".to_string())))
        );
        assert_eq!(parse_response(b"garbage"), None);
        assert_eq!(parse_response(b""), None);
    }

    #[test]
    fn the_expected_status_means_online() {
        assert_eq!(verdict(204, None, &mozilla(), 204), ProbeResult::Online);
    }

    #[test]
    fn a_redirect_points_at_the_sign_in_page() {
        let check = mozilla();
        assert_eq!(
            verdict(302, Some("https://portal.test/login"), &check, 204),
            ProbeResult::Captive("https://portal.test/login".to_string())
        );
        assert_eq!(
            verdict(307, Some("/login"), &check, 204),
            ProbeResult::Captive("http://firefox-portal-detection.com/login".to_string())
        );
        assert_eq!(
            verdict(301, Some("//portal.test/a"), &check, 204),
            ProbeResult::Captive("http://portal.test/a".to_string())
        );
    }

    #[test]
    fn anything_else_falls_back_to_the_check_url() {
        let check = mozilla();
        let fallback = ProbeResult::Captive(check.url.clone());
        assert_eq!(verdict(200, None, &check, 204), fallback);
        assert_eq!(verdict(302, None, &check, 204), fallback);
        assert_eq!(
            verdict(302, Some("javascript:alert(1)"), &check, 204),
            fallback
        );
        assert_eq!(verdict(302, Some("relative/path"), &check, 204), fallback);
        let long = format!("http://portal.test/{}", "a".repeat(MAX_URL_LEN));
        assert_eq!(verdict(302, Some(&long), &check, 204), fallback);
    }

    struct Sysfs(PathBuf);

    impl Sysfs {
        fn new(tag: &str) -> Self {
            let root =
                std::env::temp_dir().join(format!("nettray-portal-{tag}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&root);
            std::fs::create_dir_all(&root).unwrap();
            Self(root)
        }

        fn link(&self, name: &str, index: u32, operstate: &str, wireless: bool) {
            let link = self.0.join(name);
            std::fs::create_dir_all(&link).unwrap();
            std::fs::write(link.join("ifindex"), format!("{index}\n")).unwrap();
            std::fs::write(link.join("operstate"), format!("{operstate}\n")).unwrap();
            if wireless {
                std::fs::create_dir_all(link.join("wireless")).unwrap();
            }
        }
    }

    impl Drop for Sysfs {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn the_wifi_interface_is_the_wireless_link_that_is_up() {
        let sysfs = Sysfs::new("iface");
        sysfs.link("eth0", 2, "up", false);
        sysfs.link("wlan0", 3, "down", true);
        assert_eq!(wifi_interface(&sysfs.0), None);

        sysfs.link("wlan1", 4, "up", true);
        assert_eq!(wifi_interface(&sysfs.0), Some(("wlan1".to_string(), 4)));
    }
}
