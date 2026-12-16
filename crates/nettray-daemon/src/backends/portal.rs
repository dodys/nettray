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
//! A network can also announce a captive portal API (RFC 8910): networkd
//! shows its URI as `CaptivePortal` in the link description. When it does,
//! the daemon asks that API first (RFC 8908): an HTTPS GET, through the
//! Wi-Fi interface, whose certificate must match the announced host. The
//! JSON answer says whether the network is captive, where to sign in, and
//! how long the session lasts; the session end sets the next check. The
//! special URI `urn:ietf:params:capport:unrestricted` means no portal. An
//! announced URI that is not an `https` URL with a host name, or an API
//! that cannot be asked or answers nonsense, leaves the HTTP check to
//! decide, as if nothing were announced.

use std::io;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::num::NonZeroUsize;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use futures_util::StreamExt;
use nettray_core::config::PortalConfig;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::{TcpSocket, TcpStream};
use tokio::sync::mpsc;
use tokio_rustls::TlsConnector;
use tokio_rustls::rustls::pki_types::ServerName;
use tokio_rustls::rustls::{ClientConfig, RootCertStore, crypto};
use zbus::message::Type;
use zbus::{Connection, MatchRule, MessageStream, OwnedObjectPath};

const NETWORKD_SERVICE: &str = "org.freedesktop.network1";
const SYS_CLASS_NET: &str = "/sys/class/net";

/// Limit for connecting, for the TLS handshake, and separately for the
/// whole answer.
const TIMEOUT: Duration = Duration::from_secs(5);

/// The check reads no more than this; the status line and headers fit.
const MAX_RESPONSE: usize = 16 * 1024;

/// The API answer is a small JSON object; anything larger is refused.
const MAX_API_RESPONSE: usize = 64 * 1024;

/// What a network without a portal may announce instead of an API URI
/// (RFC 8910, section 2).
const UNRESTRICTED: &str = "urn:ietf:params:capport:unrestricted";

/// The media type of the API answer (RFC 8908, section 5).
const CAPTIVE_JSON: &str = "application/captive+json";

/// Longest wait an announced session time can set before the next check.
const MAX_SESSION: Duration = Duration::from_secs(24 * 60 * 60);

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
    /// The check URL answered as expected, or the API said the network is
    /// not captive: no portal.
    Online,
    /// The API said the network is not captive, for this much longer
    /// (`seconds-remaining`): the portal comes back when the session ends.
    OnlineFor(Duration),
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
    let (host, port, path) = split_url(rest, 80).map_err(invalid)?;
    Ok(CheckUrl {
        url: url.to_string(),
        host,
        port,
        path,
    })
}

/// Splits what follows `scheme://` into host, port and path.
fn split_url(rest: &str, default_port: u16) -> Result<(String, u16, String), &'static str> {
    if rest.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return Err("must not contain spaces or control characters");
    }
    let (authority, path) = match rest.find('/') {
        Some(slash) => (&rest[..slash], &rest[slash..]),
        None => (rest, "/"),
    };
    let (host, port) = if let Some(bracketed) = authority.strip_prefix('[') {
        let (host, after) = bracketed.split_once(']').ok_or("unclosed [ in the host")?;
        let port = match after.strip_prefix(':') {
            Some(port) => Some(port),
            None if after.is_empty() => None,
            None => return Err("unexpected text after the host"),
        };
        (host, port)
    } else {
        match authority.rsplit_once(':') {
            Some((host, port)) => (host, Some(port)),
            None => (authority, None),
        }
    };
    if host.is_empty() {
        return Err("has no host");
    }
    let port = match port {
        Some(port) => port.parse().map_err(|_| "has an invalid port")?,
        None => default_port,
    };
    Ok((host.to_string(), port, path.to_string()))
}

/// Where the captive portal API is: an `https` URL with a host name.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ApiUrl {
    pub(crate) host: String,
    pub(crate) port: u16,
    pub(crate) path: String,
}

/// Parses an announced API URI. RFC 8908 (section 4) requires `https`,
/// and the certificate must name the host (section 4.1), so an IP address,
/// which no DNS name in a certificate can match, is refused too. So are
/// user names in the URL, which a request never sends.
pub(crate) fn parse_api_url(uri: &str) -> Option<ApiUrl> {
    if uri.len() > MAX_URL_LEN {
        return None;
    }
    let scheme = uri.get(..8)?;
    if !scheme.eq_ignore_ascii_case("https://") {
        return None;
    }
    let rest = &uri[8..];
    let rest = rest.split('#').next().unwrap_or(rest);
    let (host, port, path) = split_url(rest, 443).ok()?;
    if host.contains('@')
        || host.parse::<IpAddr>().is_ok()
        || ServerName::try_from(host.as_str()).is_err()
    {
        return None;
    }
    Some(ApiUrl { host, port, path })
}

/// The request line and headers. No cookies, nothing about the machine.
fn request(host: &str, port: u16, default_port: u16, path: &str, accept: &str) -> String {
    let host = if host.contains(':') {
        format!("[{host}]")
    } else {
        host.to_string()
    };
    let host = if port == default_port {
        host
    } else {
        format!("{host}:{port}")
    };
    format!(
        "GET {path} HTTP/1.1\r\nHost: {host}\r\nUser-Agent: nettray\r\nAccept: {accept}\r\n\
         Cache-Control: no-cache\r\nConnection: close\r\n\r\n"
    )
}

fn check_request(check: &CheckUrl) -> String {
    request(&check.host, check.port, 80, &check.path, "*/*")
}

fn api_request(api: &ApiUrl) -> String {
    request(&api.host, api.port, 443, &api.path, CAPTIVE_JSON)
}

/// An HTTP response split up: status, headers (names in lower case), and
/// the bytes after the head.
struct Parsed<'a> {
    status: u16,
    headers: Vec<(String, String)>,
    body: &'a [u8],
    /// Whether the blank line ending the head was seen.
    complete_head: bool,
}

impl Parsed<'_> {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(header, _)| header == name)
            .map(|(_, value)| value.as_str())
    }

    fn chunked(&self) -> bool {
        self.header("transfer-encoding")
            .is_some_and(|value| value.to_ascii_lowercase().contains("chunked"))
    }

    fn content_length(&self) -> Option<usize> {
        self.header("content-length")?.parse().ok()
    }

    /// The body, decoded. `None` while it is incomplete or malformed.
    fn decoded_body(&self) -> Option<Vec<u8>> {
        if self.chunked() {
            dechunk(self.body)
        } else if let Some(length) = self.content_length() {
            self.body.get(..length).map(<[u8]>::to_vec)
        } else {
            Some(self.body.to_vec())
        }
    }
}

fn parse_http(response: &[u8]) -> Option<Parsed<'_>> {
    let end = response.windows(4).position(|window| window == b"\r\n\r\n");
    let (head, body) = match end {
        Some(end) => (&response[..end], &response[end + 4..]),
        None => (response, &response[response.len()..]),
    };
    let text = String::from_utf8_lossy(head);
    let mut lines = text.split("\r\n");
    let mut parts = lines.next()?.split_whitespace();
    if !parts.next()?.starts_with("HTTP/") {
        return None;
    }
    let status = parts.next()?.parse().ok()?;
    let headers = lines
        .filter_map(|line| {
            let (name, value) = line.split_once(':')?;
            Some((name.trim().to_ascii_lowercase(), value.trim().to_string()))
        })
        .collect();
    Some(Parsed {
        status,
        headers,
        body,
        complete_head: end.is_some(),
    })
}

/// Decodes a chunked body; `None` until the last chunk is in.
fn dechunk(mut body: &[u8]) -> Option<Vec<u8>> {
    let mut decoded = Vec::new();
    loop {
        let line_end = body.windows(2).position(|window| window == b"\r\n")?;
        let size = std::str::from_utf8(&body[..line_end]).ok()?;
        let size = size.split(';').next()?.trim();
        let size = usize::from_str_radix(size, 16).ok()?;
        body = &body[line_end + 2..];
        if size == 0 {
            return Some(decoded);
        }
        let chunk = body.get(..size)?;
        if body.get(size..size + 2)? != b"\r\n" {
            return None;
        }
        decoded.extend_from_slice(chunk);
        body = &body[size + 2..];
    }
}

/// The status code and `Location` header of an HTTP response head.
pub(crate) fn parse_response(response: &[u8]) -> Option<(u16, Option<String>)> {
    let parsed = parse_http(response)?;
    Some((parsed.status, parsed.header("location").map(str::to_string)))
}

/// Whether an API response is all in: its head ended and its body is
/// complete by `Content-Length` or the last chunk. Without either, only the
/// end of the connection says so.
fn api_response_complete(response: &[u8]) -> bool {
    parse_http(response).is_some_and(|parsed| {
        parsed.complete_head
            && (parsed.chunked() || parsed.content_length().is_some())
            && parsed.decoded_body().is_some()
    })
}

/// What the API said (RFC 8908, section 5). Keys nettray does not use are
/// ignored, as the RFC asks.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ApiAnswer {
    pub(crate) captive: bool,
    pub(crate) user_portal_url: Option<String>,
    pub(crate) seconds_remaining: Option<u64>,
}

/// Reads the API's HTTP response. Only a 200 with a JSON object holding a
/// boolean `captive` counts. The media type is not insisted on: the RFC
/// gives clients no rule for a wrong one, and the content decides.
pub(crate) fn parse_api_response(response: &[u8]) -> Option<ApiAnswer> {
    let parsed = parse_http(response)?;
    if parsed.status != 200 || !parsed.complete_head {
        return None;
    }
    let body: serde_json::Value = serde_json::from_slice(&parsed.decoded_body()?).ok()?;
    let object = body.as_object()?;
    Some(ApiAnswer {
        captive: object.get("captive")?.as_bool()?,
        user_portal_url: object
            .get("user-portal-url")
            .and_then(serde_json::Value::as_str)
            .map(str::to_string),
        seconds_remaining: object
            .get("seconds-remaining")
            .and_then(serde_json::Value::as_u64),
    })
}

/// Decides what an API answer means. A captive network's sign-in page is
/// `user-portal-url`, which must be `https` (RFC 8908, section 5); without
/// a usable one, the check URL is opened, which the portal intercepts.
pub(crate) fn api_verdict(answer: &ApiAnswer, check: &CheckUrl) -> ProbeResult {
    if answer.captive {
        let url = answer
            .user_portal_url
            .as_deref()
            .filter(|url| {
                url.get(..8)
                    .is_some_and(|scheme| scheme.eq_ignore_ascii_case("https://"))
            })
            .filter(|url| usable_url(url));
        return ProbeResult::Captive(url.unwrap_or(&check.url).to_string());
    }
    match answer.seconds_remaining {
        Some(seconds) => ProbeResult::OnlineFor(Duration::from_secs(seconds).min(MAX_SESSION)),
        None => ProbeResult::Online,
    }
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

/// TLS for the API, trusting the system's CA certificates. `None`, with a
/// warning, when there are none: the HTTP check still works without them.
fn api_tls() -> Option<TlsConnector> {
    let found = rustls_native_certs::load_native_certs();
    for error in &found.errors {
        log::debug!("loading CA certificates: {error}");
    }
    let mut roots = RootCertStore::empty();
    let (added, _) = roots.add_parsable_certificates(found.certs);
    if added == 0 {
        log::warn!("no CA certificates found: captive portal APIs will not be asked");
        return None;
    }
    let config =
        ClientConfig::builder_with_provider(Arc::new(crypto::aws_lc_rs::default_provider()))
            .with_safe_default_protocol_versions()
            .map_err(|error| log::warn!("captive portal API TLS: {error}"))
            .ok()?
            .with_root_certificates(roots)
            .with_no_client_auth();
    Some(TlsConnector::from(Arc::new(config)))
}

/// The real check: the announced API over HTTPS when there is one, else
/// HTTP; both over the Wi-Fi interface, names resolved by systemd-resolved
/// on that link.
pub(crate) struct HttpPortalProbe {
    connection: Connection,
    check: CheckUrl,
    expected_status: u16,
    sysfs_root: PathBuf,
    tls: Option<TlsConnector>,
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
            tls: api_tls(),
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

    async fn resolve(&self, ifindex: i32, host: &str) -> io::Result<Vec<IpAddr>> {
        if let Ok(address) = host.parse::<IpAddr>() {
            return Ok(vec![address]);
        }
        let resolver = ResolveProxy::new(&self.connection)
            .await
            .map_err(|error| io::Error::other(format!("systemd-resolved: {error}")))?;
        let (records, _, _) = resolver
            .resolve_hostname(ifindex, host, 0, 0)
            .await
            .map_err(|error| io::Error::other(format!("resolve {host}: {error}")))?;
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

    /// The HTTP check, for the check URL.
    async fn fetch(&self, interface: &str, address: IpAddr) -> io::Result<Vec<u8>> {
        let mut stream = connect(interface, SocketAddr::new(address, self.check.port)).await?;
        exchange(
            &mut stream,
            &check_request(&self.check),
            MAX_RESPONSE,
            |response| response.windows(4).any(|window| window == b"\r\n\r\n"),
        )
        .await
    }

    /// Asks the announced API, over TLS with the announced host's
    /// certificate. Any failure means the API is treated as absent.
    async fn query_api(
        &self,
        interface: &str,
        ifindex: i32,
        api: &ApiUrl,
    ) -> io::Result<ApiAnswer> {
        let Some(tls) = &self.tls else {
            return Err(io::Error::other("no CA certificates"));
        };
        let name = ServerName::try_from(api.host.clone())
            .map_err(|error| io::Error::new(io::ErrorKind::InvalidInput, error))?;
        let addresses = self.resolve(ifindex, &api.host).await?;
        if addresses.is_empty() {
            return Err(io::Error::other(format!("{} has no address", api.host)));
        }
        let mut last_error = io::Error::other("no address tried");
        for address in addresses.into_iter().take(2) {
            let attempt = async {
                let stream = connect(interface, SocketAddr::new(address, api.port)).await?;
                let mut stream = tokio::time::timeout(TIMEOUT, tls.connect(name.clone(), stream))
                    .await
                    .map_err(|_| {
                        io::Error::new(io::ErrorKind::TimedOut, "TLS handshake timed out")
                    })??;
                let response = exchange(
                    &mut stream,
                    &api_request(api),
                    MAX_API_RESPONSE,
                    api_response_complete,
                )
                .await?;
                parse_api_response(&response).ok_or_else(|| {
                    io::Error::new(
                        io::ErrorKind::InvalidData,
                        "not a captive portal API answer",
                    )
                })
            };
            match attempt.await {
                Ok(answer) => return Ok(answer),
                Err(error) => {
                    last_error = io::Error::new(error.kind(), format!("{address}: {error}"))
                }
            }
        }
        Err(last_error)
    }

    /// What the announced API says, if it says anything usable.
    async fn api_result(
        &self,
        interface: &str,
        ifindex: i32,
        announced: &str,
    ) -> Option<ProbeResult> {
        if announced.eq_ignore_ascii_case(UNRESTRICTED) {
            log::debug!("{interface}: the network announces it has no captive portal");
            return Some(ProbeResult::Online);
        }
        let Some(api) = parse_api_url(announced) else {
            log::debug!(
                "{interface}: ignoring the announced captive portal API {announced:?}: \
                 not an https URL with a host name"
            );
            return None;
        };
        match self.query_api(interface, ifindex, &api).await {
            Ok(answer) => {
                log::debug!("{interface}: captive portal API {announced}: {answer:?}");
                Some(api_verdict(&answer, &self.check))
            }
            Err(error) => {
                log::debug!(
                    "{interface}: captive portal API {announced} could not be asked: {error}; \
                     using the HTTP check"
                );
                None
            }
        }
    }
}

/// A TCP connection through `interface`, whatever the routing table says.
async fn connect(interface: &str, address: SocketAddr) -> io::Result<TcpStream> {
    let socket = match address {
        SocketAddr::V4(_) => TcpSocket::new_v4()?,
        SocketAddr::V6(_) => TcpSocket::new_v6()?,
    };
    socket.bind_device(Some(interface.as_bytes()))?;
    tokio::time::timeout(TIMEOUT, socket.connect(address))
        .await
        .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "connect timed out"))?
}

/// Sends `request` and reads the response, up to `limit` bytes, until
/// `done` says it is all in or the peer closes.
async fn exchange<S>(
    stream: &mut S,
    request: &str,
    limit: usize,
    done: impl Fn(&[u8]) -> bool,
) -> io::Result<Vec<u8>>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let exchange = async {
        stream.write_all(request.as_bytes()).await?;
        stream.flush().await?;
        let mut response = Vec::new();
        let mut buffer = [0u8; 4096];
        while response.len() < limit {
            let read = stream.read(&mut buffer).await?;
            if read == 0 {
                break;
            }
            response.extend_from_slice(&buffer[..read]);
            if done(&response) {
                break;
            }
        }
        Ok::<_, io::Error>(response)
    };
    tokio::time::timeout(TIMEOUT, exchange)
        .await
        .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "no answer in time"))?
}

#[async_trait::async_trait]
impl PortalProbe for HttpPortalProbe {
    async fn check(&self) -> ProbeResult {
        let Some((interface, ifindex)) = wifi_interface(&self.sysfs_root) else {
            return ProbeResult::Unavailable("no Wi-Fi interface is up".to_string());
        };
        if let Some(announced) = self.announced_portal_api(ifindex).await
            && let Some(result) = self.api_result(&interface, ifindex, &announced).await
        {
            return result;
        }

        let addresses = match self.resolve(ifindex, &self.check.host).await {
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
        let request = check_request(&mozilla());
        assert!(request.starts_with("GET /generate_204 HTTP/1.1\r\n"));
        assert!(request.contains("\r\nHost: firefox-portal-detection.com\r\n"));
        assert!(request.contains("\r\nUser-Agent: nettray\r\n"));
        assert!(!request.to_ascii_lowercase().contains("cookie"));
        assert!(request.ends_with("\r\n\r\n"));

        let request = check_request(&parse_check_url("http://[2001:db8::1]:81/x").unwrap());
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

    #[test]
    fn api_urls_must_be_https_with_a_host_name() {
        assert_eq!(
            parse_api_url("https://capport.example.net/api/X54PD39JV#frag"),
            Some(ApiUrl {
                host: "capport.example.net".to_string(),
                port: 443,
                path: "/api/X54PD39JV".to_string(),
            })
        );
        assert_eq!(
            parse_api_url("HTTPS://capport.example.net:8443").map(|api| (api.port, api.path)),
            Some((8443, "/".to_string()))
        );
        for uri in [
            "http://capport.example.net/api",
            "https://192.0.2.1/api",
            "https://[2001:db8::1]/api",
            "https://user@capport.example.net/api",
            "https://capport example.net/api",
            "https:///api",
            "urn:ietf:params:capport:unrestricted",
            "https:",
        ] {
            assert_eq!(parse_api_url(uri), None, "{uri} should be refused");
        }
        let long = format!("https://capport.example.net/{}", "a".repeat(MAX_URL_LEN));
        assert_eq!(parse_api_url(&long), None);
    }

    #[test]
    fn the_api_request_asks_for_captive_json() {
        let api = parse_api_url("https://capport.example.net/api?x=1").unwrap();
        let request = api_request(&api);
        assert!(request.starts_with("GET /api?x=1 HTTP/1.1\r\n"));
        assert!(request.contains("\r\nHost: capport.example.net\r\n"));
        assert!(request.contains("\r\nAccept: application/captive+json\r\n"));
        assert!(!request.to_ascii_lowercase().contains("cookie"));

        let api = parse_api_url("https://capport.example.net:8443/").unwrap();
        assert!(api_request(&api).contains("\r\nHost: capport.example.net:8443\r\n"));
    }

    const API_HEAD: &str = "HTTP/1.1 200 OK\r\nContent-Type: application/captive+json\r\n";

    #[test]
    fn api_answers_are_read_from_json() {
        let body = r#"{"captive": true, "user-portal-url": "https://example.org/portal.html",
                       "venue-info-url": "https://flight.example.com/info", "extra": [1]}"#;
        let response = format!("{API_HEAD}Content-Length: {}\r\n\r\n{body}", body.len());
        assert_eq!(
            parse_api_response(response.as_bytes()),
            Some(ApiAnswer {
                captive: true,
                user_portal_url: Some("https://example.org/portal.html".to_string()),
                seconds_remaining: None,
            })
        );

        let response = format!(
            "{API_HEAD}Transfer-Encoding: chunked\r\n\r\n\
             10\r\n{{\"captive\":false\r\n16;ext=1\r\n,\"seconds-remaining\":3\r\n2\r\n6}}\r\n0\r\n\r\n"
        );
        assert_eq!(
            parse_api_response(response.as_bytes()),
            Some(ApiAnswer {
                captive: false,
                user_portal_url: None,
                seconds_remaining: Some(36),
            })
        );
    }

    #[test]
    fn anything_but_a_valid_api_answer_is_refused() {
        for response in [
            "HTTP/1.1 404 Not Found\r\nContent-Length: 17\r\n\r\n{\"captive\": true}".to_string(),
            format!("{API_HEAD}\r\n{{\"user-portal-url\": \"https://example.org/\"}}"),
            format!("{API_HEAD}\r\n{{\"captive\": \"yes\"}}"),
            format!("{API_HEAD}\r\n[true]"),
            format!("{API_HEAD}\r\n<html>sign in</html>"),
            format!("{API_HEAD}Content-Length: 40\r\n\r\n{{\"captive\": true}}"),
            format!("{API_HEAD}Transfer-Encoding: chunked\r\n\r\n5\r\n{{\"cap"),
            format!("{API_HEAD}Content-Length: 17\r\n"),
        ] {
            assert_eq!(
                parse_api_response(response.as_bytes()),
                None,
                "{response:?}"
            );
        }
    }

    #[test]
    fn an_api_response_is_complete_by_length_or_last_chunk() {
        let whole = format!("{API_HEAD}Content-Length: 17\r\n\r\n{{\"captive\": true}}");
        assert!(api_response_complete(whole.as_bytes()));
        assert!(!api_response_complete(&whole.as_bytes()[..whole.len() - 1]));

        let chunked = format!("{API_HEAD}Transfer-Encoding: chunked\r\n\r\n2\r\n{{}}\r\n0\r\n\r\n");
        assert!(api_response_complete(chunked.as_bytes()));
        assert!(!api_response_complete(
            &chunked.as_bytes()[..chunked.len() - 7]
        ));

        // Neither: only the end of the connection says it is all in.
        let open = format!("{API_HEAD}\r\n{{\"captive\": true}}");
        assert!(!api_response_complete(open.as_bytes()));
    }

    fn answer(captive: bool, url: Option<&str>, seconds: Option<u64>) -> ApiAnswer {
        ApiAnswer {
            captive,
            user_portal_url: url.map(str::to_string),
            seconds_remaining: seconds,
        }
    }

    #[test]
    fn a_captive_api_answer_points_at_its_https_portal() {
        let check = mozilla();
        assert_eq!(
            api_verdict(
                &answer(true, Some("https://example.org/portal"), None),
                &check
            ),
            ProbeResult::Captive("https://example.org/portal".to_string())
        );
        let fallback = ProbeResult::Captive(check.url.clone());
        for url in [
            None,
            Some("http://example.org/portal"),
            Some("javascript:alert(1)"),
            Some("https://example.org/a b"),
        ] {
            assert_eq!(
                api_verdict(&answer(true, url, None), &check),
                fallback,
                "{url:?}"
            );
        }
    }

    #[test]
    fn an_open_api_answer_carries_the_session_time() {
        let check = mozilla();
        assert_eq!(
            api_verdict(&answer(false, None, None), &check),
            ProbeResult::Online
        );
        assert_eq!(
            api_verdict(&answer(false, None, Some(326)), &check),
            ProbeResult::OnlineFor(Duration::from_secs(326))
        );
        assert_eq!(
            api_verdict(&answer(false, None, Some(u64::MAX)), &check),
            ProbeResult::OnlineFor(MAX_SESSION)
        );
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
