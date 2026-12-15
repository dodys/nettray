// SPDX-License-Identifier: MIT
use nettray_core::config::Config;

#[test]
fn portal_detection_defaults_to_the_mozilla_check() {
    let config: Config = toml::from_str("").unwrap();
    assert!(config.portal.enabled);
    assert_eq!(
        config.portal.check_url,
        "http://firefox-portal-detection.com/generate_204"
    );
    assert_eq!(config.portal.expected_status, 204);
}

#[test]
fn portal_detection_can_be_configured_or_disabled() {
    let config: Config = toml::from_str(
        "[portal]\nenabled = false\ncheck_url = \"http://example.test/ok\"\nexpected_status = 200\n",
    )
    .unwrap();
    assert!(!config.portal.enabled);
    assert_eq!(config.portal.check_url, "http://example.test/ok");
    assert_eq!(config.portal.expected_status, 200);
}

#[test]
fn empty_configuration_uses_safe_defaults() {
    let config: Config = toml::from_str("").unwrap();
    assert!(config.prefer_wired.enabled);
    assert_eq!(config.wireguard.config_dir, "/etc/wireguard");
    assert_eq!(config.openvpn.config_dir, "/etc/openvpn/client");
    assert!(config.wired.interfaces.is_empty());
}

#[test]
fn wired_interfaces_can_be_explicitly_configured() {
    let config: Config = toml::from_str(
        r#"
        [wired]
        interfaces = ["enp2s0", "eth0"]
        "#,
    )
    .unwrap();
    assert_eq!(config.wired.interfaces, ["enp2s0", "eth0"]);
}

#[test]
fn prefer_wired_can_be_disabled() {
    let config: Config = toml::from_str(
        r#"
        [prefer_wired]
        enabled = false
        "#,
    )
    .unwrap();
    assert!(!config.prefer_wired.enabled);
}
