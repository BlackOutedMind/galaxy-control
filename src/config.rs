//! Where the Samsung sign-in is kept.

use std::path::PathBuf;

use anyhow::Result;
use serde::Deserialize;

#[derive(Default, Deserialize)]
pub struct FileConfig {
    pub device_name: Option<String>,
    /// Options that the background service shares with, such as `--pointer-speed`.
    #[serde(default)]
    pub share_options: Vec<String>,
}

pub fn try_config_dir() -> Result<PathBuf> {
    if let Some(dir) = std::env::var_os("GALAXY_CONTROL_CONFIG_DIR") {
        return Ok(dir.into());
    }
    if let Some(base) = std::env::var_os("XDG_CONFIG_HOME") {
        return Ok(PathBuf::from(base).join("galaxy-control"));
    }
    if let Some(home) = std::env::var_os("HOME") {
        return Ok(PathBuf::from(home).join(".config/galaxy-control"));
    }
    anyhow::bail!("neither HOME nor XDG_CONFIG_HOME is set")
}

pub fn config_dir() -> PathBuf {
    try_config_dir().unwrap_or_else(|_| ".".into())
}

pub fn load() -> FileConfig {
    std::fs::read_to_string(config_dir().join("config.toml"))
        .ok()
        .and_then(|text| toml::from_str(&text).ok())
        .unwrap_or_default()
}
