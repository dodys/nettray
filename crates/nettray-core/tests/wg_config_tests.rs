// SPDX-License-Identifier: MIT
use nettray_core::wg_config::{load, parse};
use std::io;

const SAMPLE: &str = r#"
# A wg-quick style profile
[Interface]
PrivateKey = AAECAwQFBgcICQoLDA0OD/Dh0sO0pZaHeGlaSzwtHg8=  # inline comment
Address = 10.6.0.30/24, fd00::30/64
DNS = 10.6.0.1
ListenPort = 51820
MTU = 1420
FwMark = 0x1234
Table = 12345
SaveConfig = true

[Peer]
PublicKey = KibNnuF++lnKCDUQWKthVhLR/+WXraszAe9EYoO2aBE=
PresharedKey = AAECAwQFBgcICQoLDA0OD/Dh0sO0pZaHeGlaSzwtHg8=
AllowedIPs = 0.0.0.0/0, ::/0
Endpoint = vpn.example.com:51820
PersistentKeepalive = 25

[Peer]
PublicKey = Tk4xMzJjbTdaTVU1Wk4xMzJjbTdaTVU1Wk4xMzIjbTda=
AllowedIPs = 10.6.0.0/24
Endpoint = 192.0.2.1:51820
"#;

#[test]
fn parses_a_full_profile() {
    let profile = parse("office", SAMPLE).expect("valid profile");
    assert_eq!(profile.name, "office");
    assert_eq!(
        profile.private_key,
        "AAECAwQFBgcICQoLDA0OD/Dh0sO0pZaHeGlaSzwtHg8="
    );
    assert_eq!(profile.addresses, ["10.6.0.30/24", "fd00::30/64"]);
    assert_eq!(profile.dns, ["10.6.0.1"]);
    assert_eq!(profile.listen_port, Some(51820));
    assert_eq!(profile.mtu, Some(1420));
    assert_eq!(profile.fwmark, Some(0x1234));
    assert_eq!(profile.table.as_deref(), Some("12345"));
    assert_eq!(profile.peers.len(), 2);

    let first = &profile.peers[0];
    assert_eq!(
        first.public_key,
        "KibNnuF++lnKCDUQWKthVhLR/+WXraszAe9EYoO2aBE="
    );
    assert!(first.preshared_key.is_some());
    assert_eq!(first.allowed_ips, ["0.0.0.0/0", "::/0"]);
    assert_eq!(first.endpoint.as_deref(), Some("vpn.example.com:51820"));
    assert_eq!(first.persistent_keepalive, Some(25));

    let second = &profile.peers[1];
    assert_eq!(second.allowed_ips, ["10.6.0.0/24"]);
    assert!(second.preshared_key.is_none());
    assert!(second.persistent_keepalive.is_none());
}

#[test]
fn unknown_keys_are_ignored() {
    let profile = parse("office", SAMPLE).expect("valid profile");
    // SaveConfig is not a nettray key and must not fail parsing.
    assert!(profile.table.is_some());
}

#[test]
fn missing_private_key_is_an_error() {
    let error =
        parse("broken", "[Interface]\nAddress = 10.0.0.1/24\n").expect_err("missing PrivateKey");
    assert_eq!(error.kind(), io::ErrorKind::InvalidData);
    assert!(error.to_string().contains("missing PrivateKey"));
}

#[test]
fn peer_without_public_key_is_an_error() {
    let error = parse(
        "broken",
        "[Interface]\nPrivateKey = AAECAwQFBgcICQoLDA0OD/Dh0sO0pZaHeGlaSzwtHg8=\n[Peer]\nAllowedIPs = 10.0.0.0/24\n",
    )
    .expect_err("missing PublicKey");
    assert!(error.to_string().contains("missing PublicKey"));
}

#[test]
fn duplicate_interface_section_is_an_error() {
    let content = "[Interface]\nPrivateKey = k\n[Interface]\nPrivateKey = k\n";
    let error = parse("dup", content).expect_err("duplicate section");
    assert!(error.to_string().contains("duplicate [Interface]"));
}

#[test]
fn unknown_keys_in_the_interface_section_are_ignored() {
    // `PublicKey` is only meaningful in [Peer]; elsewhere it is an
    // unknown key and must not fail parsing.
    let content = "[Interface]\nPrivateKey = k\nPublicKey = k\n";
    let profile = parse("stray", content).expect("unknown keys are ignored");
    assert!(profile.peers.is_empty());
}

#[test]
fn fwmark_accepts_hex_and_decimal() {
    let content = "[Interface]\nPrivateKey = k\nFwMark = 0xcafe\n";
    assert_eq!(parse("hex", content).unwrap().fwmark, Some(0xcafe));
    let content = "[Interface]\nPrivateKey = k\nFwMark = 51820\n";
    assert_eq!(parse("dec", content).unwrap().fwmark, Some(51820));
}

#[test]
fn profile_names_must_not_escape_the_config_dir() {
    for name in ["../secret", "sub/dir", ".hidden", ""] {
        assert!(load("/tmp", name).is_err(), "name must be rejected: {name}");
    }
}

#[test]
fn load_reads_a_profile_from_the_config_dir() {
    let dir = std::env::temp_dir().join(format!("nettray-wg-test-{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("create temp dir");
    std::fs::write(dir.join("home.conf"), SAMPLE).expect("write profile");

    let profile = load(dir.to_str().unwrap(), "home").expect("load profile");
    assert_eq!(profile.name, "home");
    assert_eq!(profile.peers.len(), 2);

    std::fs::remove_dir_all(&dir).expect("cleanup");
}
