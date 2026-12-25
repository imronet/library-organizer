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
pub const DEFAULT_NOTIFICATIONS_ENABLED: bool = true;
pub const APPDATA_CONFIG_SUBPATH: &[&str] = &["CERBERONI", "library-organizer", "config.toml"];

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

fn default_notifications_enabled() -> bool {
    DEFAULT_NOTIFICATIONS_ENABLED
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
    #[serde(default = "default_notifications_enabled")]
    pub notifications_enabled: bool,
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

/// Resolves the `config.toml` path for the tray GUI binary:
/// 1. Explicit `--config <path>` if provided.
/// 2. `config.toml` alongside the current executable.
/// 3. `%APPDATA%\CERBERONI\library-organizer\config.toml`.
pub fn resolve_config_path(explicit: Option<&Path>) -> Result<PathBuf, String> {
    let exe_dir = std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(Path::to_path_buf));
    let appdata_dir = std::env::var_os("APPDATA").map(PathBuf::from);
    resolve_config_path_with(explicit, exe_dir.as_deref(), appdata_dir.as_deref())
}

pub fn resolve_config_path_with(
    explicit: Option<&Path>,
    exe_dir: Option<&Path>,
    appdata_dir: Option<&Path>,
) -> Result<PathBuf, String> {
    if let Some(path) = explicit {
        return Ok(path.to_path_buf());
    }

    let mut checked = Vec::new();

    if let Some(dir) = exe_dir {
        let candidate = dir.join("config.toml");
        if candidate.is_file() {
            return Ok(candidate);
        }
        checked.push(candidate.display().to_string());
    }

    if let Some(appdata) = appdata_dir {
        let mut candidate = appdata.to_path_buf();
        for segment in APPDATA_CONFIG_SUBPATH {
            candidate.push(segment);
        }
        if candidate.is_file() {
            return Ok(candidate);
        }
        checked.push(candidate.display().to_string());
    }

    Err(format!(
        "no config.toml found (checked: {})",
        if checked.is_empty() {
            "none".to_string()
        } else {
            checked.join(", ")
        }
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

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
            notifications_enabled: true,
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
        assert!(cfg.notifications_enabled);
    }

    #[test]
    fn resolves_config_path_by_precedence() {
        let dir = tempdir().unwrap();
        let exe_dir = dir.path().join("bin");
        let appdata_dir = dir.path().join("appdata");
        fs::create_dir_all(&exe_dir).unwrap();
        fs::create_dir_all(appdata_dir.join("CERBERONI").join("library-organizer")).unwrap();

        let explicit = dir.path().join("custom.toml");
        assert_eq!(
            resolve_config_path_with(Some(&explicit), Some(&exe_dir), Some(&appdata_dir)).unwrap(),
            explicit
        );

        // Neither exists yet -> error
        assert!(resolve_config_path_with(None, Some(&exe_dir), Some(&appdata_dir)).is_err());

        // AppData fallback exists
        let appdata_cfg = appdata_dir
            .join("CERBERONI")
            .join("library-organizer")
            .join("config.toml");
        fs::write(&appdata_cfg, "# appdata").unwrap();
        assert_eq!(
            resolve_config_path_with(None, Some(&exe_dir), Some(&appdata_dir)).unwrap(),
            appdata_cfg
        );

        // Executable-adjacent config takes precedence over AppData
        let exe_cfg = exe_dir.join("config.toml");
        fs::write(&exe_cfg, "# exe").unwrap();
        assert_eq!(
            resolve_config_path_with(None, Some(&exe_dir), Some(&appdata_dir)).unwrap(),
            exe_cfg
        );
    }
}
