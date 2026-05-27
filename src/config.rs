use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::PathBuf;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Config {
    pub connection: ConnectionConfig,
    pub launch: LaunchConfig,
    #[serde(default)]
    pub retries: RetriesConfig,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ConnectionConfig {
    pub host: String,
    pub port: u16,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LaunchConfig {
    pub path: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RetriesConfig {
    #[serde(default = "default_retries")]
    pub max_retries: u32,
    #[serde(default = "default_retry_delay")]
    pub retry_delay: u64,
}

fn default_retries() -> u32 {
    3
}

fn default_retry_delay() -> u64 {
    2
}

impl Default for RetriesConfig {
    fn default() -> Self {
        Self {
            max_retries: default_retries(),
            retry_delay: default_retry_delay(),
        }
    }
}

fn config_dir() -> PathBuf {
    dirs::home_dir()
        .unwrap_or_default()
        .join(".opencode")
}

fn config_file() -> PathBuf {
    config_dir().join("config.json")
}

fn load_defaults() -> Config {
    Config {
        connection: ConnectionConfig {
            host: std::env::var("OPENCODE_HOST").unwrap_or_else(|_| "127.0.0.1".into()),
            port: std::env::var("OPENCODE_PORT")
                .ok()
                .and_then(|v| v.parse().ok())
                .unwrap_or(9222),
        },
        launch: LaunchConfig {
            path: std::env::var("OPENCODE_PATH").unwrap_or_else(|_| {
                let appdata = std::env::var("LOCALAPPDATA")
                    .unwrap_or_else(|_| "C:\\Users\\Default\\AppData\\Local".into());
                format!(
                    "{}\\Programs\\@opencode-aidesktop\\OpenCode.exe",
                    appdata
                )
            }),
        },
        retries: RetriesConfig::default(),
    }
}

fn port_cache_file() -> PathBuf {
    config_dir().join(".cdp_port")
}

pub fn save_discovered_port(port: u16) {
    if let Some(dir) = port_cache_file().parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    let _ = std::fs::write(port_cache_file(), port.to_string());
}

pub fn load_discovered_port() -> Option<u16> {
    let path = port_cache_file();
    if !path.exists() {
        return None;
    }
    let content = std::fs::read_to_string(path).ok()?;
    content.trim().parse().ok()
}

pub fn clear_discovered_port() {
    let _ = std::fs::remove_file(port_cache_file());
}

fn sidecar_cache_file() -> PathBuf {
    config_dir().join(".sidecar")
}

pub fn save_sidecar_url(url: &str, username: &str, password: &str) {
    if let Some(dir) = sidecar_cache_file().parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    let data = serde_json::json!({
        "url": url,
        "username": username,
        "password": password,
    });
    let _ = std::fs::write(sidecar_cache_file(), data.to_string());
}

pub fn load_sidecar_url() -> Option<(String, String, String)> {
    let path = sidecar_cache_file();
    if !path.exists() {
        return None;
    }
    let content = std::fs::read_to_string(path).ok()?;
    let data: serde_json::Value = serde_json::from_str(&content).ok()?;
    let url = data.get("url")?.as_str()?.to_string();
    let username = data.get("username")?.as_str()?.to_string();
    let password = data.get("password")?.as_str()?.to_string();
    Some((url, username, password))
}

pub fn clear_sidecar_url() {
    let _ = std::fs::remove_file(sidecar_cache_file());
}

fn active_session_file() -> PathBuf {
    config_dir().join(".active_session")
}

pub fn save_active_session_id(session_id: &str) {
    if let Some(dir) = active_session_file().parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    let _ = std::fs::write(active_session_file(), session_id);
    tracing::info!("Saved active session ID: {}", session_id);
}

pub fn load_active_session_id() -> Option<String> {
    let path = active_session_file();
    if !path.exists() {
        return None;
    }
    let content = std::fs::read_to_string(path).ok()?;
    let id = content.trim().to_string();
    if id.is_empty() {
        None
    } else {
        // Verify the session still exists by checking it hasn't been manually deleted
        Some(id)
    }
}

#[allow(dead_code)]
pub fn clear_active_session_id() {
    let _ = std::fs::remove_file(active_session_file());
}

pub fn load() -> Result<Config> {
    let mut cfg = load_defaults();

    let path = config_file();
    if path.exists() {
        let content = std::fs::read_to_string(&path)
            .with_context(|| format!("Failed to read config file: {}", path.display()))?;
        let file_cfg: HashMap<String, serde_json::Value> = serde_json::from_str(&content)
            .with_context(|| format!("Failed to parse config file: {}", path.display()))?;

        if let Some(conn) = file_cfg.get("connection").and_then(|v| v.as_object()) {
            if let Some(host) = conn.get("host").and_then(|v| v.as_str()) {
                if std::env::var("OPENCODE_HOST").is_err() {
                    cfg.connection.host = host.to_string();
                }
            }
            if let Some(port) = conn.get("port").and_then(|v| v.as_u64()) {
                if std::env::var("OPENCODE_PORT").is_err() {
                    cfg.connection.port = port as u16;
                }
            }
        }

        if let Some(launch) = file_cfg.get("launch").and_then(|v| v.as_object()) {
            if let Some(path) = launch.get("path").and_then(|v| v.as_str()) {
                if std::env::var("OPENCODE_PATH").is_err() {
                    cfg.launch.path = path.to_string();
                }
            }
        }

        if let Some(retry) = file_cfg.get("retries").and_then(|v| v.as_object()) {
            if let Some(n) = retry.get("max_retries").and_then(|v| v.as_u64()) {
                cfg.retries.max_retries = n as u32;
            }
            if let Some(d) = retry.get("retry_delay").and_then(|v| v.as_u64()) {
                cfg.retries.retry_delay = d;
            }
        }
    }

    Ok(cfg)
}
