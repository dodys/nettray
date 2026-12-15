// SPDX-License-Identifier: MIT
use std::io;

/// One `[Peer]` section of a wg-quick style configuration.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct WgPeer {
    pub public_key: String,
    pub preshared_key: Option<String>,
    pub allowed_ips: Vec<String>,
    pub endpoint: Option<String>,
    pub persistent_keepalive: Option<u16>,
}

/// A parsed wg-quick style WireGuard profile.
///
/// Mirrors the subset of wg-quick keys nettray applies: `PrivateKey`,
/// `Address`, `ListenPort`, `MTU`, `FwMark`, `Table` and `[Peer]` sections
/// with `PublicKey`, `PresharedKey`, `AllowedIPs`, `Endpoint` and
/// `PersistentKeepalive`. Unknown keys are ignored, so profiles written for
/// wg-quick keep parsing.
///
/// `DNS` entries are applied by the daemon's WireGuard backend through
/// systemd-resolved, as wg-quick does.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct WgProfile {
    pub name: String,
    pub private_key: String,
    pub addresses: Vec<String>,
    pub dns: Vec<String>,
    pub listen_port: Option<u16>,
    pub mtu: Option<u32>,
    pub fwmark: Option<u32>,
    pub table: Option<String>,
    pub peers: Vec<WgPeer>,
}

/// Parses a wg-quick style configuration into a [`WgProfile`].
pub fn parse(name: &str, content: &str) -> io::Result<WgProfile> {
    let mut profile = WgProfile {
        name: name.to_string(),
        ..Default::default()
    };
    let mut section = String::new();
    let mut interface_seen = false;

    for (line_number, raw) in content.lines().enumerate() {
        let line = strip_comment(raw).trim().to_string();
        if line.is_empty() {
            continue;
        }

        if line.starts_with('[') {
            section = line
                .trim_start_matches('[')
                .trim_end_matches(']')
                .to_lowercase();
            match section.as_str() {
                "interface" => {
                    if interface_seen {
                        return Err(duplicate_section(name, "Interface", line_number + 1));
                    }
                    interface_seen = true;
                }
                "peer" => profile.peers.push(WgPeer::default()),
                other => {
                    return Err(bad_config(
                        name,
                        format!("unsupported section [{other}] on line {}", line_number + 1),
                    ));
                }
            }
            continue;
        }

        let Some((key, value)) = line.split_once('=') else {
            return Err(bad_config(
                name,
                format!("expected key = value on line {}", line_number + 1),
            ));
        };
        let key = key.trim().to_lowercase();
        let value = value.trim().to_string();
        let error =
            |message: String| bad_config(name, format!("{message} (line {})", line_number + 1));

        match (section.as_str(), key.as_str()) {
            ("interface", "privatekey") => profile.private_key = value,
            ("interface", "address") => profile.addresses = split_list(&value),
            ("interface", "dns") => profile.dns = split_list(&value),
            ("interface", "listenport") => {
                profile.listen_port = Some(
                    value
                        .parse()
                        .map_err(|_| error(format!("invalid ListenPort: {value}")))?,
                )
            }
            ("interface", "mtu") => {
                profile.mtu = Some(
                    value
                        .parse()
                        .map_err(|_| error(format!("invalid MTU: {value}")))?,
                )
            }
            ("interface", "fwmark") => {
                profile.fwmark = Some(
                    parse_fwmark(&value).map_err(|_| error(format!("invalid FwMark: {value}")))?,
                )
            }
            ("interface", "table") => profile.table = Some(value),
            ("peer", "publickey") => {
                peer(&mut profile, line_number)?.public_key = value;
            }
            ("peer", "presharedkey") => {
                peer(&mut profile, line_number)?.preshared_key = Some(value);
            }
            ("peer", "allowedips") => {
                peer(&mut profile, line_number)?.allowed_ips = split_list(&value);
            }
            ("peer", "endpoint") => {
                peer(&mut profile, line_number)?.endpoint = Some(value);
            }
            ("peer", "persistentkeepalive") => {
                peer(&mut profile, line_number)?.persistent_keepalive = Some(
                    value
                        .parse()
                        .map_err(|_| error(format!("invalid PersistentKeepalive: {value}")))?,
                );
            }
            // Unknown keys are ignored so wg-quick profiles keep parsing.
            _ => {}
        }
    }

    if profile.private_key.is_empty() {
        return Err(bad_config(
            name,
            "missing PrivateKey in [Interface]".to_string(),
        ));
    }
    for peer in &profile.peers {
        if peer.public_key.is_empty() {
            return Err(bad_config(name, "missing PublicKey in [Peer]".to_string()));
        }
    }

    Ok(profile)
}

/// Loads `<config_dir>/<profile>.conf` and parses it.
pub fn load(config_dir: &str, profile: &str) -> io::Result<WgProfile> {
    validate_profile_name(profile)?;
    let path = format!("{config_dir}/{profile}.conf");
    let content = std::fs::read_to_string(&path)?;
    parse(profile, &content)
}

fn validate_profile_name(profile: &str) -> io::Result<()> {
    if profile.is_empty()
        || profile.contains('/')
        || profile.contains('\\')
        || profile.starts_with('.')
        || profile.contains("..")
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("invalid profile name: {profile}"),
        ));
    }
    Ok(())
}

fn peer(profile: &mut WgProfile, line_number: usize) -> io::Result<&mut WgPeer> {
    profile.peers.last_mut().ok_or_else(|| {
        bad_config(
            &profile.name,
            format!(
                "key outside of a [Peer] section on line {}",
                line_number + 1
            ),
        )
    })
}

fn strip_comment(line: &str) -> &str {
    let hash = line.find('#').unwrap_or(line.len());
    let semicolon = line.find(';').unwrap_or(line.len());
    &line[..hash.min(semicolon)]
}

fn split_list(value: &str) -> Vec<String> {
    value
        .split(',')
        .map(str::trim)
        .filter(|item| !item.is_empty())
        .map(str::to_string)
        .collect()
}

fn parse_fwmark(value: &str) -> Result<u32, std::num::ParseIntError> {
    if let Some(hex) = value
        .strip_prefix("0x")
        .or_else(|| value.strip_prefix("0X"))
    {
        u32::from_str_radix(hex, 16)
    } else {
        value.parse()
    }
}

fn bad_config(profile: &str, message: String) -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        format!("invalid WireGuard profile {profile}: {message}"),
    )
}

fn duplicate_section(profile: &str, section: &str, line: usize) -> io::Error {
    bad_config(
        profile,
        format!("duplicate [{section}] section on line {line}"),
    )
}
