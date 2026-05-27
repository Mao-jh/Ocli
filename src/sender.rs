use anyhow::{bail, Context, Result};
use futures_util::{SinkExt, StreamExt};
use serde::{Deserialize, Serialize};
use std::io::{BufRead, BufReader};
use std::net::TcpStream;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};
use tokio_tungstenite::connect_async;
use tokio_tungstenite::tungstenite::Message;

use crate::config::{self, Config};

#[derive(Debug, Deserialize)]
pub(crate) struct PageInfo {
    #[allow(dead_code)]
    id: String,
    pub(crate) title: String,
    #[allow(dead_code)]
    url: String,
    #[serde(rename = "type")]
    pub(crate) page_type: String,
    #[serde(rename = "webSocketDebuggerUrl")]
    pub(crate) ws_url: Option<String>,
}

#[derive(Debug, Serialize, Clone)]
pub(crate) struct CdpRequest {
    pub(crate) id: u64,
    pub(crate) method: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) params: Option<serde_json::Value>,
}

#[derive(Debug, Deserialize)]
struct CdpResponse {
    id: Option<u64>,
    result: Option<serde_json::Value>,
    error: Option<CdpError>,
}

#[derive(Debug, Deserialize)]
struct CdpError {
    message: String,
    code: i64,
}

pub fn is_port_open(host: &str, port: u16) -> bool {
    TcpStream::connect_timeout(
        &format!("{}:{}", host, port).parse().unwrap(),
        Duration::from_secs(1),
    )
    .is_ok()
}

fn quick_cdp_check(host: &str, port: u16) -> bool {
    TcpStream::connect_timeout(
        &format!("{}:{}", host, port).parse().unwrap(),
        Duration::from_millis(200),
    )
    .is_ok()
}



/// Extract port from `DevTools listening on ws://HOST:PORT/...`.
fn parse_devtools_port(line: &str) -> Option<u16> {
    let s = line.find("ws://")?;
    let after_ws = &line[s + 5..]; // skip "ws://"
    let host_port = after_ws.split('/').next()?; // "127.0.0.1:58368"
    let port_str = host_port.split(':').nth(1)?; // "58368"
    port_str.parse().ok()
}

/// Launch OpenCode and parse DevTools port from its stderr output.
/// Chrome/Tauri always prints `DevTools listening on ws://HOST:PORT/...` to stderr.
/// After finding the port, stderr is kept open (drained in background) to prevent
/// the OpenCode process from crashing with EPIPE when writing further log output.
fn launch_and_get_port(cfg: &Config) -> Result<u16> {
    let mut child = Command::new(&cfg.launch.path)
        .args(["--remote-debugging-port", &cfg.connection.port.to_string()])
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .context("Failed to launch OpenCode")?;

    let stderr = child.stderr.take().context("Failed to capture stderr")?;
    let (tx, rx) = std::sync::mpsc::channel();

    std::thread::spawn(move || {
        let reader = BufReader::new(stderr);
        for line in reader.lines() {
            match line {
                Ok(l) => {
                    tracing::debug!("[stderr] {l}");
                    if l.contains("DevTools listening on ws://") {
                        let _ = tx.send(l);
                        // Don't return — keep draining stderr to prevent EPIPE crash
                    }
                }
                Err(_) => return,
            }
        }
    });

    match rx.recv_timeout(Duration::from_secs(20)) {
        Ok(line) => {
            let port = parse_devtools_port(&line)
                .context("解析 DevTools 端口失败")?;
            tracing::info!("Discovered DevTools port: {port}");
            Ok(port)
        }
        Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
            bail!("超时：OpenCode 启动 20 秒后未输出 DevTools 地址")
        }
        Err(_) => {
            bail!("OpenCode 进程已退出，未输出 DevTools 地址")
        }
    }
}

async fn try_cdp_port_async(host: &str, port: u16) -> bool {
    if !quick_cdp_check(host, port) {
        return false;
    }
    let url = format!("http://{host}:{port}/json/version");
    let client = match reqwest::Client::builder()
        .no_proxy()
        .timeout(Duration::from_millis(500))
        .build()
    {
        Ok(c) => c,
        _ => return false,
    };
    let resp = match client.get(&url).send().await {
        Ok(r) => r,
        _ => return false,
    };
    let body: serde_json::Value = match resp.json().await {
        Ok(b) => b,
        _ => return false,
    };
    body.get("Browser").is_some() || body.get("webSocketDebuggerUrl").is_some()
}

pub async fn discover_cdp_port(host: &str, config_port: u16) -> Option<u16> {
    if try_cdp_port_async(host, config_port).await {
        return Some(config_port);
    }
    None
}

pub fn launch_opencode(cfg: &Config) -> Result<Option<u16>> {
    if is_port_open(&cfg.connection.host, cfg.connection.port) {
        tracing::info!("OpenCode is already running on port {}", cfg.connection.port);
        return Ok(None);
    }

    let port = launch_and_get_port(cfg)?;
    config::save_discovered_port(port);
    tracing::info!("Discovered DevTools port: {port}");
    Ok(Some(port))
}

pub fn kill_opencode(cfg: &Config) -> Result<()> {
    let exe_name = Path::new(&cfg.launch.path)
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("OpenCode.exe");

    let output = Command::new("taskkill")
        .args(["/f", "/im", exe_name])
        .output()?;

    if output.status.success() {
        tracing::info!("Killed OpenCode process: {exe_name}");
    } else {
        let stderr = String::from_utf8_lossy(&output.stderr);
        if stderr.contains("not found") || stderr.contains("不存在") {
            tracing::info!("No running OpenCode process found");
        } else {
            tracing::warn!("Failed to kill OpenCode: {stderr}");
        }
    }

    std::thread::sleep(Duration::from_secs(1));
    Ok(())
}

pub fn restart_opencode(cfg: &Config) -> Result<Option<u16>> {
    kill_opencode(cfg)?;

    // 等待旧端口释放
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        if !is_port_open(&cfg.connection.host, cfg.connection.port) {
            break;
        }
        std::thread::sleep(Duration::from_millis(300));
    }

    let port = launch_and_get_port(cfg)?;
    config::save_discovered_port(port);
    tracing::info!("Restarted OpenCode, DevTools port: {port}");
    Ok(Some(port))
}

pub async fn list_pages(host: &str, port: u16) -> Result<Vec<PageInfo>> {
    let url = format!("http://{host}:{port}/json");
    let client = reqwest::Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(3))
        .build()?;
    let resp = client
        .get(&url)
        .timeout(Duration::from_secs(3))
        .send()
        .await?;
    let pages: Vec<PageInfo> = resp.json().await?;
    Ok(pages)
}

pub(crate) async fn send_cdp_commands(
    ws_url: &str,
    cmds: &[CdpRequest],
    expected_ids: &[u64],
) -> Result<Vec<serde_json::Value>> {
    tokio::time::timeout(Duration::from_secs(3), async {
        let (ws, _) = connect_async(ws_url)
            .await
            .with_context(|| format!("Failed to connect to {ws_url}"))?;

        let (mut writer, mut reader) = ws.split();

        for cmd in cmds {
            writer
                .send(Message::Text(serde_json::to_string(cmd)?.into()))
                .await?;
        }

        let mut results: Vec<(u64, serde_json::Value)> = Vec::new();
        let mut needed: Vec<u64> = expected_ids.to_vec();

        while !needed.is_empty() {
            match reader.next().await {
                Some(Ok(Message::Text(text))) => {
                    let resp: CdpResponse = serde_json::from_str(&text)?;
                    if let Some(id) = resp.id {
                        if let Some(pos) = needed.iter().position(|n| *n == id) {
                            if let Some(err) = resp.error {
                                bail!("CDP error: {} (code {})", err.message, err.code);
                            }
                            results.push((id, resp.result.unwrap_or_default()));
                            needed.remove(pos);
                        }
                    }
                }
                Some(Ok(Message::Close(_))) => break,
                Some(Err(e)) => bail!("WebSocket error: {e}"),
                None => break,
                _ => {}
            }
        }

        results.sort_by_key(|(id, _)| *id);
        Ok(results.into_iter().map(|(_, v)| v).collect())
    })
    .await
    .context("CDP 命令超时")?
}

fn make_eval_req(id: u64, js: &str) -> CdpRequest {
    CdpRequest {
        id,
        method: "Runtime.evaluate".into(),
        params: Some(serde_json::json!({
            "expression": js,
            "returnByValue": true,
            "awaitPromise": false,
        })),
    }
}

/// Resolve the effective CDP port from discovered port, cached port, or config default.
pub fn resolve_port(cfg: &Config, discovered_port: Option<u16>) -> u16 {
    if let Some(p) = discovered_port {
        config::save_discovered_port(p);
        return p;
    }
    let cached = config::load_discovered_port();
    if let Some(p) = cached {
        if quick_cdp_check(&cfg.connection.host, p) {
            return p;
        }
        config::clear_discovered_port();
    }
    cfg.connection.port
}

pub async fn send_message(
    msg: &str,
    cfg: &Config,
    target_title: Option<&str>,
    retries: u32,
    discovered_port: Option<u16>,
) -> Result<String> {
    let host = &cfg.connection.host;
    let port = resolve_port(cfg, discovered_port);

    if !is_port_open(host, port) {
        bail!(
            "无法连接 OpenCode ({}:{})。请先以调试模式启动 OpenCode",
            host,
            port
        );
    }

    let max_retries = if retries > 0 { retries } else { cfg.retries.max_retries };

    for attempt in 1..=max_retries {
        match try_send(msg, host, port, target_title).await {
            Ok(r) => return Ok(r),
            Err(e) => {
                if attempt < max_retries {
                    eprintln!("[WARN] 第{}/{}次尝试失败: {e}", attempt, max_retries);
                    tokio::time::sleep(Duration::from_secs(cfg.retries.retry_delay)).await;
                } else {
                    bail!("发送失败（重试{max_retries}次后）: {e}");
                }
            }
        }
    }

    bail!("发送失败");
}

async fn try_send(
    msg: &str,
    host: &str,
    port: u16,
    target_title: Option<&str>,
) -> Result<String> {
    let pages = list_pages(host, port).await?;

    let candidates: Vec<&PageInfo> = pages
        .iter()
        .filter(|p| {
            // 只尝试普通页面（排除 worker、iframe 等非可视页面）
            if p.page_type != "page" {
                return false;
            }
            if let Some(target) = target_title {
                p.title.contains(target)
            } else {
                // 优先匹配 OpenCode 页面，减少无效页面的 CDP 超时等待
                let url = &p.url;
                url.contains("oc://") || url.contains("opencode") || url.contains("localhost") || url.contains("127.0.0.1") || url.starts_with("file://")
            }
        })
        .collect();

    if candidates.is_empty() {
        let hint = if let Some(t) = target_title {
            format!("匹配 '{t}' 的")
        } else {
            "可用".into()
        };
        bail!("未找到{hint}页面");
    }

    for page in &candidates {
        let ws_url = match page.ws_url.as_deref() {
            Some(u) => u,
            None => continue,
        };

        // 检查并聚焦输入框 —— 合并为一次 eval
        let check_js = r#"(() => {
            const el = document.querySelector('[data-component="prompt-input"]');
            if (!el) return false;
            el.focus();
            if (el.isContentEditable) {
                el.innerText = '';
            } else if (el.tagName === 'TEXTAREA' || el.tagName === 'INPUT') {
                el.value = '';
            }
            el.dispatchEvent(new Event('input', { bubbles: true }));
            return true;
        })()"#;

        let insert_req = CdpRequest {
            id: 2,
            method: "Input.insertText".into(),
            params: Some(serde_json::json!({ "text": msg })),
        };

        let enter_down = CdpRequest {
            id: 3,
            method: "Input.dispatchKeyEvent".into(),
            params: Some(serde_json::json!({
                "type": "rawKeyDown",
                "windowsVirtualKeyCode": 13,
                "key": "Enter",
                "code": "Enter",
                "text": "\r",
                "unmodifiedText": "\r",
            })),
        };

        let enter_up = CdpRequest {
            id: 4,
            method: "Input.dispatchKeyEvent".into(),
            params: Some(serde_json::json!({
                "type": "keyUp",
                "windowsVirtualKeyCode": 13,
                "key": "Enter",
                "code": "Enter",
            })),
        };

        let check_req = make_eval_req(1, check_js);

        // 单次连接，批量发送所有命令
        let results = match send_cdp_commands(
            ws_url,
            &[check_req, insert_req, enter_down, enter_up],
            &[1, 2, 3, 4],
        )
        .await
        {
            Ok(r) => r,
            Err(e) => {
                tracing::debug!("Skipping page '{}': {e}", page.title);
                continue;
            }
        };

        // 检查第一个结果：输入框是否存在
        match results
            .first()
            .and_then(|v| v.get("result"))
            .and_then(|v| v.get("value"))
            .and_then(|v| v.as_bool())
        {
            Some(true) => {}
            Some(false) => {
                tracing::debug!("Skipping page '{}': prompt-input not found", page.title);
                continue;
            }
            None => {
                bail!("页面 '{}' 返回异常结果: 无法确认输入框状态", page.title);
            }
        }

        tracing::info!("Message sent to page '{}'", page.title);
        return Ok("发送成功".into());
    }

    bail!("未找到聊天页面（没有检测到 prompt-input 组件）");
}

/// Read chat content from the OpenCode page via CDP JavaScript injection.
/// Tries all pages and returns the one with the most assistant blocks for consistency.
pub async fn read_chat(
    host: &str,
    port: u16,
    _target_title: Option<&str>,
) -> Result<String> {
    let pages = list_pages(host, port).await?;

    let candidates: Vec<&PageInfo> = pages
        .iter()
        .filter(|p| {
            // 只尝试普通页面，排除 worker、iframe 等
            if p.page_type != "page" {
                return false;
            }
            let url = &p.url;
            url.contains("oc://") || url.contains("opencode") || url.contains("localhost") || url.contains("127.0.0.1") || url.starts_with("file://")
        })
        .collect();

    if candidates.is_empty() {
        bail!("未找到匹配的页面");
    }

    let js = r#"(() => {
    try {
        const msgs = Array.from(document.querySelectorAll('[data-message-id]'))
            .flatMap(el => {
                const parts = [];
                const userSlot = el.querySelector('[data-slot="user-message-text"]');
                if (userSlot) {
                    const t = userSlot.textContent.trim();
                    if (t) parts.push('user\n' + t);
                }
                const aiSlots = el.querySelectorAll('[data-slot="text-part-body"]');
                for (const s of aiSlots) {
                    const t = s.textContent.trim();
                    if (t) parts.push('assistant\n' + t);
                }
                return parts;
            })
            .filter(t => t.length > 10);
        if (msgs.length > 0) return msgs.join('\n\n===\n\n');
        const list = document.querySelector('[data-slot="session-turn-list"]');
        if (list) {
            const text = list.textContent.trim();
            if (text) return text;
        }
        return '';
    } catch(e) { return 'Error: ' + e.message; }
})()"#;

    // Try pages in order, return first one with assistant content
    for page in &candidates {
        let ws_url = match page.ws_url.as_deref() {
            Some(u) => u,
            None => continue,
        };

        let req = make_eval_req(1, js);
        let results = match send_cdp_commands(ws_url, &[req], &[1]).await {
            Ok(r) => r,
            Err(e) => {
                tracing::debug!("read_chat: skip page '{}': {e}", page.title);
                continue;
            }
        };

        if let Some(val) = results
            .first()
            .and_then(|v| v.get("result"))
            .and_then(|v| v.get("value"))
            .and_then(|v| v.as_str())
        {
            let content = val.to_string();
            if !content.is_empty() && content != "null" {
                return Ok(content);
            }
        }
    }

    bail!("无法读取聊天内容");
}

/// Extract only the text content of the latest assistant reply from full chat output.
/// Returns empty string if no assistant message is found.
pub fn extract_last_assistant_reply(content: &str) -> &str {
    let parts: Vec<&str> = content.split("\n\n===\n\n").collect();
    for part in parts.iter().rev() {
        if let Some(rest) = part.strip_prefix("assistant\n") {
            return rest.trim();
        }
    }
    parts.last().map(|p| p.trim()).unwrap_or("")
}

/// Send a message to a specific session via the sidecar HTTP API (fire-and-forget).
pub async fn send_message_via_sidecar(
    msg: &str,
    session_id: &str,
    info: &crate::sidecar::SidecarInfo,
) -> Result<String> {
    crate::sidecar::send_prompt_async(info, session_id, msg).await?;
    Ok("发送成功 (via sidecar API)".into())
}

/// Send a message via sidecar API and wait for the assistant reply.
/// Uses `time.completed` field to detect when the assistant has finished generating.
pub async fn send_and_wait_via_sidecar(
    msg: &str,
    session_id: &str,
    info: &crate::sidecar::SidecarInfo,
    timeout_secs: u64,
) -> Result<String> {
    let initial_messages = crate::sidecar::read_session_messages(info, session_id).await.unwrap_or_default();
    let initial_msg_count = initial_messages.len();

    // Send the message asynchronously
    crate::sidecar::send_prompt_async(info, session_id, msg).await?;

    let start = std::time::Instant::now();
    let timeout_dur = std::time::Duration::from_secs(timeout_secs.max(30));

    // Poll for assistant completion via time.completed
    loop {
        if start.elapsed() > timeout_dur {
            bail!("等待响应超时（{}秒）", timeout_secs);
        }

        tokio::time::sleep(std::time::Duration::from_millis(500)).await;

        let messages = crate::sidecar::read_session_messages(info, session_id)
            .await
            .unwrap_or_default();

        // Look for a new assistant message that has time.completed set
        if messages.len() > initial_msg_count {
            for msg in messages.iter().rev() {
                let role = msg.get("info")
                    .and_then(|i| i.get("role"))
                    .and_then(|v| v.as_str())
                    .unwrap_or("");
                if role != "assistant" {
                    continue;
                }
                // Check for errors
                if let Some(err) = msg.get("info").and_then(|i| i.get("error")) {
                    let err_msg = err.get("data")
                        .and_then(|d| d.get("message"))
                        .and_then(|v| v.as_str())
                        .or_else(|| err.get("name").and_then(|v| v.as_str()))
                        .unwrap_or("Unknown error");
                    bail!("AI 响应错误: {err_msg}");
                }
                // Check if the assistant has completed (time.completed is a number)
                let is_completed = msg.get("info")
                    .and_then(|i| i.get("time"))
                    .and_then(|t| t.get("completed"))
                    .map_or(false, |v| v.is_number());

                if is_completed {
                    let text = crate::sidecar::extract_assistant_reply_single(msg);
                    if !text.is_empty() {
                        return Ok(text);
                    }
                }
            }
        }
    }
}

/// Read chat text from a specific session via the sidecar API.
pub async fn read_chat_via_sidecar(
    session_id: &str,
    info: &crate::sidecar::SidecarInfo,
) -> Result<String> {
    let messages = crate::sidecar::read_session_messages(info, session_id).await?;
    let mut output = String::new();
    for msg in &messages {
        // Message structure: { info: { role: "user"|"assistant", ... }, parts: [{type: "text", text: "..."}, ...] }
        let role = msg.get("info")
            .and_then(|i| i.get("role"))
            .and_then(|v| v.as_str())
            .unwrap_or("?");
        let mut text = String::new();
        if let Some(parts) = msg.get("parts").and_then(|v| v.as_array()) {
            for part in parts {
                // Try "text" field first (TextPart)
                if let Some(t) = part.get("text").and_then(|v| v.as_str()) {
                    text.push_str(t);
                }
                // Also try "content" field (some part types use this)
                else if let Some(c) = part.get("content").and_then(|v| v.as_str()) {
                    text.push_str(c);
                }
            }
        }
        // Fallback: try info.error for error messages
        if text.is_empty() && role == "assistant" {
            if let Some(err) = msg.get("info").and_then(|i| i.get("error")) {
                let err_msg = err.get("data")
                    .and_then(|d| d.get("message"))
                    .and_then(|v| v.as_str())
                    .or_else(|| err.get("name").and_then(|v| v.as_str()))
                    .unwrap_or("Unknown API error");
                text = format!("[Error: {err_msg}]");
            }
        }
        if !text.is_empty() {
            if !output.is_empty() {
                output.push_str("\n\n===\n\n");
            }
            output.push_str(&format!("{role}\n{text}"));
        }
    }
    Ok(output)
}

/// Check if the loading spinner has disappeared from the DOM.
/// When the spinner is gone, the assistant has completed generating.
async fn is_spinner_gone(host: &str, port: u16) -> Result<bool> {
    let pages = list_pages(host, port).await?;

    let candidates: Vec<&PageInfo> = pages
        .iter()
        .filter(|p| {
            if p.page_type != "page" || p.ws_url.is_none() {
                return false;
            }
            let url = &p.url;
            url.contains("oc://") || url.contains("opencode") || url.contains("localhost") || url.contains("127.0.0.1") || url.starts_with("file://")
        })
        .collect();

    let js = r#"document.querySelector('[data-component="spinner"]') === null"#;

    for page in &candidates {
        let ws_url = match page.ws_url.as_deref() {
            Some(u) => u,
            None => continue,
        };
        let req = make_eval_req(1, js);
        match send_cdp_commands(ws_url, &[req], &[1]).await {
            Ok(results) => {
                if let Some(val) = results
                    .first()
                    .and_then(|v| v.get("result"))
                    .and_then(|v| v.get("value"))
                    .and_then(|v| v.as_bool())
                {
                    return Ok(val);
                }
            }
            Err(e) => {
                tracing::debug!("Spinner check: skip page '{}': {e}", page.title);
                continue;
            }
        }
    }

    // If we can't determine, assume spinner is still there (safe default)
    Ok(false)
}

/// Send a message then wait for the loading spinner to disappear.
/// Uses DOM `[data-component="spinner"]` detection instead of text comparison.
pub async fn send_and_wait(
    msg: &str,
    cfg: &Config,
    target_title: Option<&str>,
    retries: u32,
    discovered_port: Option<u16>,
    timeout_secs: u64,
) -> Result<String> {
    let host = &cfg.connection.host;
    let port = resolve_port(cfg, discovered_port);

    // Send the message
    send_message(msg, cfg, target_title, retries, Some(port)).await?;

    let start = Instant::now();
    let timeout_dur = Duration::from_secs(timeout_secs.max(30));

    // Wait a moment for the spinner to appear
    tokio::time::sleep(Duration::from_millis(500)).await;

    // Poll for spinner to disappear (indicating task completion)
    loop {
        if start.elapsed() > timeout_dur {
            bail!("等待响应超时（{}秒）", timeout_secs);
        }

        match is_spinner_gone(host, port).await {
            Ok(true) => {
                tracing::info!("Spinner disappeared — task complete");
                break;
            }
            Ok(false) => {
                tokio::time::sleep(Duration::from_millis(500)).await;
            }
            Err(e) => {
                tracing::debug!("Spinner check error: {e}, retrying...");
                tokio::time::sleep(Duration::from_secs(1)).await;
            }
        }
    }

    // Short grace period for final DOM updates
    tokio::time::sleep(Duration::from_millis(300)).await;

    // Read the final text-part-body content
    read_chat(host, port, target_title).await
}
