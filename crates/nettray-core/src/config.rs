// SPDX-License-Identifier: MIT
use serde::Deserialize;

#[derive(Debug, Clone, Deserialize, Default)]
pub struct Config {
    #[serde(default)]
    pub prefer_wired: PreferWiredConfig,
    #[serde(default)]
    pub wired: WiredConfig,
    #[serde(default)]
    pub wireguard: WireguardConfig,
    #[serde(default)]
    pub openvpn: OpenvpnConfig,
}

#[derive(Debug, Clone, Deserialize, Default)]
pub struct WiredConfig {
    #[serde(default)]
    pub interfaces: Vec<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct PreferWiredConfig {
    #[serde(default = "default_true")]
    pub enabled: bool,
}

impl Default for PreferWiredConfig {
    fn default() -> Self {
        Self {
            enabled: default_true(),
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
pub struct WireguardConfig {
    #[serde(default = "default_wireguard_dir")]
    pub config_dir: String,
}

impl Default for WireguardConfig {
    fn default() -> Self {
        Self {
            config_dir: default_wireguard_dir(),
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
pub struct OpenvpnConfig {
    #[serde(default = "default_openvpn_dir")]
    pub config_dir: String,
}

impl Default for OpenvpnConfig {
    fn default() -> Self {
        Self {
            config_dir: default_openvpn_dir(),
        }
    }
}

fn default_true() -> bool {
    true
}

fn default_wireguard_dir() -> String {
    "/etc/wireguard".into()
}

fn default_openvpn_dir() -> String {
    "/etc/openvpn/client".into()
}

impl Config {
    pub fn load(path: &str) -> Result<Self, std::io::Error> {
        let content = std::fs::read_to_string(path)?;
        toml::from_str(&content)
            .map_err(|error| std::io::Error::new(std::io::ErrorKind::InvalidData, error))
    }
}
