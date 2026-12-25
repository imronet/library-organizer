use std::fs;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};

use serde::Deserialize;

use crate::organizer::{
    ReleaseTypeLabels, DEFAULT_ALBUMS_DIR, DEFAULT_EPS_DIR, DEFAULT_SINGLES_DIR,
};

pub const DEFAULT_WAKE_BIND_ADDR: &str = "127.0.0.1:8788";
pub const DEFAULT_POLL_INTERVAL_SECS: u64 = 300;
pub const DEFAULT_HTTP_TIMEOUT_SECS: u64 = 60;

fn default_wake_bind_addr() -> String {
    DEFAULT_WAKE_BIND_ADDR.to_string()
}

fn default_poll_interval_secs() -> u64 {
    DEFAULT_POLL_INTERVAL_SECS
}

fn default_http_timeout_secs() -> u64 {
    DEFAULT_HTTP_TIMEOUT_SECS
}

fn default_albums_dir_name() -> String {
    DEFAULT_ALBUMS_DIR.to_string()
}

fn default_singles_dir_name() -> String {
    DEFAULT_SINGLES_DIR.to_string()
}

fn default_eps_dir_name() -> String {
    DEFAULT_EPS_DIR.to_string()
}

#[derive(Debug, Clone, Deserialize)]
pub struct Config {
    pub beast_base_url: String,
    pub lan_token: String,
    #[serde(default = "default_wake_bind_addr")]
    pub wake_bind_addr: String,
    pub staging_dir: PathBuf,
    pub organized_dir: PathBuf,
    pub untagged_dir: PathBuf,
    pub state_db_path: PathBuf,
    #[serde(default = "default_poll_interval_secs")]
    pub poll_interval_secs: u64,
    #[serde(default = "default_http_timeout_secs")]
    pub http_timeout_secs: u64,
    #[serde(default)]
    pub log_dir: Option<PathBuf>,
    #[serde(default = "default_albums_dir_name")]
    pub albums_dir_name: String,
    #[serde(default = "default_singles_dir_name")]
    pub singles_dir_name: String,
    #[serde(default = "default_eps_dir_name")]
    pub eps_dir_name: String,
}

impl Config {
    pub fn load(path: &Path) -> Result<Self, String> {
        let raw = fs::read_to_string(path)
            .map_err(|e| format!("failed to read config '{}': {e}", path.display()))?;
        let cfg: Config = toml::from_str(&raw)
            .map_err(|e| format!("failed to parse TOML config '{}': {e}", path.display()))?;
        Ok(cfg)
    }

    pub fn validate(&self, require_network: bool) -> Result<(), String> {
        if require_network {
            let trimmed_url = self.beast_base_url.trim();
            if !(trimmed_url.starts_with("http://") || trimmed_url.starts_with("https://")) {
                return Err("beast_base_url must start with http:// or https://".to_string());
            }
            if self.lan_token.trim().is_empty() {
                return Err("lan_token must not be empty".to_string());
            }

            let addr: SocketAddr = self.wake_bind_addr.parse().map_err(|e| {
                format!(
                    "wake_bind_addr '{}' is not a valid socket address: {e}",
                    self.wake_bind_addr
                )
            })?;
            if addr.ip().is_unspecified() {
                return Err(
                    "wake_bind_addr must bind to a specific interface (Tailscale, LAN, or loopback), never 0.0.0.0 or ::"
                        .to_string(),
                );
            }
        }

        if self.staging_dir.as_os_str().is_empty() {
            return Err("staging_dir must not be empty".to_string());
        }
        if self.organized_dir.as_os_str().is_empty() {
            return Err("organized_dir must not be empty".to_string());
        }
        if self.untagged_dir.as_os_str().is_empty() {
            return Err("untagged_dir must not be empty".to_string());
        }
        if self.state_db_path.as_os_str().is_empty() {
            return Err("state_db_path must not be empty".to_string());
        }
        if self.poll_interval_secs == 0 {
            return Err("poll_interval_secs must be greater than 0".to_string());
        }
        if self.http_timeout_secs == 0 {
            return Err("http_timeout_secs must be greater than 0".to_string());
        }
        Ok(())
    }

    pub fn effective_log_dir(&self) -> PathBuf {
        if let Some(dir) = &self.log_dir {
            return dir.clone();
        }
        if let Some(parent) = self.state_db_path.parent() {
            if !parent.as_os_str().is_empty() {
                return parent.join("logs");
            }
        }
        PathBuf::from("logs")
    }

    pub fn release_labels(&self) -> ReleaseTypeLabels {
        ReleaseTypeLabels {
            singles: self.singles_dir_name.clone(),
            eps: self.eps_dir_name.clone(),
            albums: self.albums_dir_name.clone(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_config() -> Config {
        Config {
            beast_base_url: "http://100.64.0.10:8787".to_string(),
            lan_token: "test-secret-token".to_string(),
            wake_bind_addr: "127.0.0.1:8788".to_string(),
            staging_dir: PathBuf::from("staging"),
            organized_dir: PathBuf::from("organized"),
            untagged_dir: PathBuf::from("untagged"),
            state_db_path: PathBuf::from("state/state.db"),
            poll_interval_secs: 300,
            http_timeout_secs: 60,
            log_dir: None,
            albums_dir_name: DEFAULT_ALBUMS_DIR.to_string(),
            singles_dir_name: DEFAULT_SINGLES_DIR.to_string(),
            eps_dir_name: DEFAULT_EPS_DIR.to_string(),
        }
    }

    #[test]
    fn rejects_wildcard_bind_address() {
        let mut cfg = sample_config();
        cfg.wake_bind_addr = "0.0.0.0:8788".to_string();
        assert!(cfg.validate(true).is_err());

        cfg.wake_bind_addr = "[::]:8788".to_string();
        assert!(cfg.validate(true).is_err());
    }

    #[test]
    fn accepts_specific_bind_address_and_defaults() {
        let cfg = sample_config();
        assert!(cfg.validate(true).is_ok());
        assert_eq!(cfg.release_labels().albums, "Álbumes");
    }
}
