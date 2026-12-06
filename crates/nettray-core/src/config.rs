// SPDX-License-Identifier: MIT
use serde::Deserialize;

#[derive(Debug, Clone, Deserialize, Default)]
pub struct Config {
    #[serde(default)]
    pub wired: WiredConfig,
    #[serde(default)]
    pub openvpn: OpenvpnConfig,
}

#[derive(Debug, Clone, Deserialize, Default)]
pub struct WiredConfig {
    #[serde(default)]
    pub interfaces: Vec<String>,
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
