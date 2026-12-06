// SPDX-License-Identifier: MIT
use nettray_core::config::Config;

#[test]
fn empty_configuration_uses_safe_defaults() {
    let config: Config = toml::from_str("").unwrap();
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
