use anyhow::{bail, Result};
use serde::Deserialize;
use std::time::Duration;

use crate::config;
use crate::sender::{self, PageInfo};

#[derive(Debug, Clone)]
pub(crate) struct SidecarInfo {
    pub(crate) url: String,
    pub(crate) username: String,
    pub(crate) password: String,
}

#[derive(Debug, Deserialize)]
#[allow(dead_code)]
pub(crate) struct SessionSummary {
    pub(crate) id: String,
    pub(crate) title: String,
    pub(crate) directory: Option<String>,
    #[serde(rename = "projectID")]
    pub(crate) project_id: Option<String>,
    #[serde(rename = "workspaceID")]
    pub(crate) workspace_id: Option<String>,
    #[serde(rename = "parentID")]
    pub(crate) parent_id: Option<String>,
    pub(crate) slug: Option<String>,
    #[serde(default)]
    pub(crate) time: Option<SessionTime>,
}

#[derive(Debug, Deserialize)]
#[allow(dead_code)]
pub(crate) struct SessionTime {
    pub(crate) created: Option<i64>,
    pub(crate) updated: Option<i64>,
    #[serde(default)]
    pub(crate) archived: Option<i64>,
    #[serde(default)]
    pub(crate) compacting: Option<i64>,
}

/// Discover the sidecar HTTP API URL and credentials via CDP.
/// Uses CDP `Runtime.evaluate` with `awaitPromise: true` to call
/// `window.api.awaitInitialization()` which returns `{url, username, password}`.
pub(crate) async fn discover_sidecar_info(
    host: &str,
    port: u16,
) -> Result<SidecarInfo> {
    let pages = sender::list_pages(host, port).await?;

    let candidates: Vec<&PageInfo> = pages.iter().filter(|p| p.ws_url.is_some()).collect();

    if candidates.is_empty() {
        bail!("No debuggable pages found on CDP endpoint");
    }

    let js = r#"window.api.awaitInitialization(()=>{}).then(d=>JSON.stringify(d))"#;

    for page in &candidates {
        let ws_url = match page.ws_url.as_deref() {
            Some(u) => u,
            None => continue,
        };

        let req = CdpEvalAwait {
            id: 1,
            method: "Runtime.evaluate".into(),
            params: Some(serde_json::json!({
                "expression": js,
                "returnByValue": true,
                "awaitPromise": true,
            })),
        };

        let results = match sender::send_cdp_commands(ws_url, &[req.into()], &[1]).await {
            Ok(r) => r,
            Err(e) => {
                tracing::debug!("Sidecar discovery: skipping page '{}': {e}", page.title);
                continue;
            }
        };

        if let Some(result_val) = results
            .first()
            .and_then(|v| v.get("result"))
            .and_then(|v| v.get("value"))
            .and_then(|v| v.as_str())
        {
            let parsed: serde_json::Value = match serde_json::from_str(result_val) {
                Ok(v) => v,
                Err(e) => {
                    tracing::debug!("Failed to parse sidecar info JSON: {e}");
                    continue;
                }
            };

            let url = parsed.get("url").and_then(|v| v.as_str());
            let username = parsed.get("username").and_then(|v| v.as_str());
            let password = parsed.get("password").and_then(|v| v.as_str());

            if let (Some(url), Some(username), Some(password)) = (url, username, password) {
                let info = SidecarInfo {
                    url: url.to_string(),
                    username: username.to_string(),
                    password: password.to_string(),
                };
                config::save_sidecar_url(&info.url, &info.username, &info.password);
                tracing::info!("Discovered sidecar URL: {}", info.url);
                return Ok(info);
            }
        }
    }

    bail!("Failed to discover sidecar URL");
}

/// Resolve sidecar info from cache or CDP discovery.
pub(crate) async fn resolve_sidecar_info(
    host: &str,
    port: u16,
) -> Result<SidecarInfo> {
    if let Some((url, username, password)) = config::load_sidecar_url() {
        // Quick check that the sidecar is still alive (use short timeout)
        let health_url = format!("{url}/global/health");
        let auth = base64_encode(&format!("{username}:{password}"));
        let client = reqwest::Client::builder()
            .no_proxy()
            .timeout(Duration::from_millis(800))
            .build()?;
        let resp = client
            .get(&health_url)
            .header("Authorization", format!("Basic {auth}"))
            .send()
            .await;
        match resp {
            Ok(r) if r.status().is_success() => {
                return Ok(SidecarInfo { url, username, password });
            }
            _ => {
                config::clear_sidecar_url();
            }
        }
    }
    discover_sidecar_info(host, port).await
}

fn basic_auth_header(username: &str, password: &str) -> String {
    format!("Basic {}", base64_encode(&format!("{username}:{password}")))
}

fn base64_encode(s: &str) -> String {
    const CHARS: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let bytes = s.as_bytes();
    let mut result = String::new();
    for chunk in bytes.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = if chunk.len() > 1 { chunk[1] as u32 } else { 0 };
        let b2 = if chunk.len() > 2 { chunk[2] as u32 } else { 0 };
        let triple = (b0 << 16) | (b1 << 8) | b2;
        result.push(CHARS[((triple >> 18) & 0x3F) as usize] as char);
        result.push(CHARS[((triple >> 12) & 0x3F) as usize] as char);
        if chunk.len() > 1 {
            result.push(CHARS[((triple >> 6) & 0x3F) as usize] as char);
        } else {
            result.push('=');
        }
        if chunk.len() > 2 {
            result.push(CHARS[(triple & 0x3F) as usize] as char);
        } else {
            result.push('=');
        }
    }
    result
}

/// Send a prompt to a specific session via the sidecar HTTP API.
/// POST /session/:sessionID/prompt_async — fire and forget, returns immediately.
pub(crate) async fn send_prompt_async(
    info: &SidecarInfo,
    session_id: &str,
    message: &str,
) -> Result<()> {
    let client = reqwest::Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(15))
        .build()?;

    let body = serde_json::json!({
        "parts": [{"type": "text", "text": message}]
    });

    let resp = client
        .post(format!("{}/session/{}/prompt_async", info.url, session_id))
        .header("Authorization", basic_auth_header(&info.username, &info.password))
        .header("Content-Type", "application/json")
        .json(&body)
        .send()
        .await?;

    if !resp.status().is_success() {
        let status = resp.status();
        let body_text = resp.text().await.unwrap_or_default();
        bail!("Failed to send async prompt (HTTP {}): {body_text}", status.as_u16());
    }

    Ok(())
}

/// Read messages from a session via the sidecar HTTP API.
/// GET /session/:sessionID/message
pub(crate) async fn read_session_messages(
    info: &SidecarInfo,
    session_id: &str,
) -> Result<Vec<serde_json::Value>> {
    let client = reqwest::Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(10))
        .build()?;

    let resp = client
        .get(format!("{}/session/{}/message", info.url, session_id))
        .header("Authorization", basic_auth_header(&info.username, &info.password))
        .send()
        .await?;

    if !resp.status().is_success() {
        let status = resp.status();
        let body_text = resp.text().await.unwrap_or_default();
        bail!("Failed to read messages (HTTP {}): {body_text}", status.as_u16());
    }

    let messages: Vec<serde_json::Value> = resp.json().await?;
    Ok(messages)
}

/// Extract assistant reply text from a single message.
pub(crate) fn extract_assistant_reply_single(msg: &serde_json::Value) -> String {
    let role = msg.get("info")
        .and_then(|i| i.get("role"))
        .and_then(|v| v.as_str())
        .unwrap_or("");
    if role != "assistant" {
        return String::new();
    }
    // Extract text from parts
    if let Some(parts) = msg.get("parts").and_then(|v| v.as_array()) {
        let mut text = String::new();
        for part in parts {
            // Try "text" field (TextPart)
            if let Some(t) = part.get("text").and_then(|v| v.as_str()) {
                text.push_str(t);
            }
            // Try "content" field (some part types)
            else if let Some(c) = part.get("content").and_then(|v| v.as_str()) {
                text.push_str(c);
            }
        }
        if !text.is_empty() {
            return text;
        }
    }
    String::new()
}

/// Get session status via the sidecar HTTP API.
/// GET /session/status
#[allow(dead_code)]
pub(crate) async fn get_session_status(
    info: &SidecarInfo,
) -> Result<serde_json::Value> {
    let client = reqwest::Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(5))
        .build()?;

    let resp = client
        .get(format!("{}/session/status", info.url))
        .header("Authorization", basic_auth_header(&info.username, &info.password))
        .send()
        .await?;

    if !resp.status().is_success() {
        let status = resp.status();
        let body_text = resp.text().await.unwrap_or_default();
        bail!("Failed to get session status (HTTP {}): {body_text}", status.as_u16());
    }

    Ok(resp.json().await?)
}

/// Create a new session via the sidecar HTTP API.
/// POST /session with optional parameters.
pub(crate) async fn create_session(
    info: &SidecarInfo,
    title: Option<&str>,
    directory: Option<&str>,
) -> Result<SessionSummary> {
    let client = reqwest::Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(10))
        .build()?;

    // All fields optional - only include non-None values
    let body: serde_json::Value = {
        let mut m = serde_json::Map::new();
        if let Some(t) = title {
            m.insert("title".into(), serde_json::Value::String(t.to_string()));
        }
        serde_json::Value::Object(m)
    };

    let mut req = client
        .post(format!("{}/session", info.url))
        .header("Authorization", basic_auth_header(&info.username, &info.password))
        .header("Content-Type", "application/json");
    if let Some(d) = directory {
        req = req.query(&[("directory", d)]);
    }
    let resp = req.json(&body).send().await?;

    if !resp.status().is_success() {
        let status = resp.status();
        let body_text = resp.text().await.unwrap_or_default();
        bail!("Failed to create session (HTTP {}): {body_text}", status.as_u16());
    }

    let session: SessionSummary = resp.json().await?;
    Ok(session)
}

/// List all sessions via the sidecar HTTP API.
/// GET /session
pub(crate) async fn list_sessions(
    info: &SidecarInfo,
    directory: Option<&str>,
) -> Result<Vec<SessionSummary>> {
    let client = reqwest::Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(10))
        .build()?;

    let mut req = client
        .get(format!("{}/session", info.url))
        .header("Authorization", basic_auth_header(&info.username, &info.password));
    if let Some(d) = directory {
        req = req.query(&[("directory", d)]);
    }

    let resp = req.send().await?;
    if !resp.status().is_success() {
        let status = resp.status();
        let body_text = resp.text().await.unwrap_or_default();
        bail!("Failed to list sessions (HTTP {}): {body_text}", status.as_u16());
    }

    let sessions: Vec<SessionSummary> = resp.json().await?;
    Ok(sessions)
}

// ---- CDP helpers (mirror sender.rs patterns but with awaitPromise support) ----

#[derive(Debug, serde::Serialize)]
struct CdpEvalAwait {
    id: u64,
    method: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    params: Option<serde_json::Value>,
}

impl From<CdpEvalAwait> for sender::CdpRequest {
    fn from(c: CdpEvalAwait) -> Self {
        sender::CdpRequest {
            id: c.id,
            method: c.method,
            params: c.params,
        }
    }
}