use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::path::PathBuf;

fn config_dir() -> PathBuf {
    dirs::home_dir()
        .unwrap_or_default()
        .join(".opencode")
}

fn history_file() -> PathBuf {
    config_dir().join("history.jsonl")
}

fn templates_dir() -> PathBuf {
    config_dir().join("templates")
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HistoryEntry {
    pub time: Option<String>,
    pub message: Option<String>,
    pub result: Option<String>,
    #[serde(default)]
    pub response: Option<String>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct Template {
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
}

pub fn get_recent_history(n: usize) -> Result<Vec<HistoryEntry>> {
    let path = history_file();
    if !path.exists() {
        return Ok(Vec::new());
    }
    let content = std::fs::read_to_string(&path)
        .with_context(|| format!("Failed to read history: {}", path.display()))?;
    let mut entries: Vec<HistoryEntry> = Vec::new();
    for line in content.lines() {
        if line.trim().is_empty() {
            continue;
        }
        if let Ok(entry) = serde_json::from_str::<HistoryEntry>(line) {
            entries.push(entry);
        }
    }
    let start = if entries.len() > n { entries.len() - n } else { 0 };
    Ok(entries[start..].to_vec())
}

pub fn list_templates() -> Result<std::collections::BTreeMap<String, Template>> {
    let dir = templates_dir();
    if !dir.exists() {
        return Ok(std::collections::BTreeMap::new());
    }
    let mut templates = std::collections::BTreeMap::new();
    for entry in std::fs::read_dir(&dir).with_context(|| format!("Failed to read templates dir: {}", dir.display()))? {
        let entry = entry?;
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) != Some("json") {
            continue;
        }
        let name = path.file_stem().and_then(|s| s.to_str()).map(|s| s.to_string());
        let content = std::fs::read_to_string(&path)?;
        if let Ok(tpl) = serde_json::from_str::<Template>(&content) {
            if let Some(n) = name {
                templates.insert(n, tpl);
            }
        }
    }
    Ok(templates)
}

pub fn add_template(name: &str, message: &str, description: Option<&str>) -> Result<()> {
    let dir = templates_dir();
    std::fs::create_dir_all(&dir)?;
    let tpl = Template {
        message: message.to_string(),
        description: description.map(|s| s.to_string()),
    };
    let path = dir.join(format!("{name}.json"));
    let content = serde_json::to_string_pretty(&tpl)?;
    std::fs::write(&path, content)?;
    Ok(())
}

pub fn remove_template(name: &str) -> Result<()> {
    let path = templates_dir().join(format!("{name}.json"));
    if path.exists() {
        std::fs::remove_file(&path)?;
        Ok(())
    } else {
        anyhow::bail!("Template '{name}' not found");
    }
}

/// Append a history entry to the JSONL history file.
pub fn append_history(
    message: &str,
    result: &str,
    response: Option<&str>,
) -> Result<()> {
    use std::io::Write;

    let entry = HistoryEntry {
        time: Some(chrono::Local::now().format("%Y-%m-%d %H:%M:%S").to_string()),
        message: Some(message.to_string()),
        result: Some(result.to_string()),
        response: response.map(|s| s.to_string()),
    };
    let path = history_file();
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)
        .with_context(|| format!("无法写入历史文件: {}", path.display()))?;
    let mut line = serde_json::to_string(&entry)?;
    line.push('\n');
    file.write_all(line.as_bytes())?;
    Ok(())
}
