// SPDX-License-Identifier: MIT
use serde::Deserialize;

#[derive(Debug, Clone, Deserialize, Default)]
pub struct Config {
    #[serde(default)]
    pub wired: WiredConfig,
}

#[derive(Debug, Clone, Deserialize, Default)]
pub struct WiredConfig {
    #[serde(default)]
    pub interfaces: Vec<String>,
}

impl Config {
    pub fn load(path: &str) -> Result<Self, std::io::Error> {
        let content = std::fs::read_to_string(path)?;
        toml::from_str(&content)
            .map_err(|error| std::io::Error::new(std::io::ErrorKind::InvalidData, error))
    }
}
