mod config;
mod sender;
mod sidecar;
mod storage;

use anyhow::{Context, Result};
use clap::{Parser, Subcommand};
use std::io::Read;

#[derive(Parser)]
#[command(name = "oc", version = "2.1.0", about = "OpenCode 消息自动发送工具")]
struct Cli {
    #[command(subcommand)]
    command: Command,

    #[arg(short = 'v', long = "verbose", global = true, action = clap::ArgAction::Count)]
    verbose: u8,
}

#[derive(Subcommand)]
enum Command {
    /// 发送消息到 OpenCode 聊天窗口
    Send {
        /// 消息内容
        message: Option<String>,

        /// 从 stdin 读取消息
        #[arg(short = 's', long = "stdin")]
        stdin: bool,

        /// 从文件读取消息
        #[arg(short = 'f', long = "file")]
        file: Option<String>,

        /// 目标页面标题（子串匹配）
        #[arg(short = 't', long = "target")]
        target: Option<String>,

        /// 自动启动 OpenCode（如已运行则跳过）
        #[arg(long = "auto-launch")]
        auto_launch: bool,

        /// 重启 OpenCode 调试模式后再发送
        #[arg(long = "restart")]
        restart: bool,

        /// 重试次数
        #[arg(long = "retries")]
        retries: Option<u32>,

        /// 使用已保存的消息模板
        #[arg(short = 'T', long = "template")]
        template: Option<String>,

        /// 发送后等待回复
        #[arg(long = "wait")]
        wait: bool,

        /// 等待超时时间（秒，默认 300）
        #[arg(long = "timeout", default_value = "300")]
        timeout: u64,

        /// 创建新会话后再发送（保证干净上下文）
        #[arg(long = "new")]
        new_session: bool,
    },

    /// 读取 OpenCode 聊天窗口内容
    Read {
        /// 仅读取最后一条回复
        #[arg(long = "last")]
        last: bool,

        /// 目标页面标题（子串匹配）
        #[arg(short = 't', long = "target")]
        target: Option<String>,
    },

    /// 检查 OpenCode 连接状态
    Status {
        /// 自动启动 OpenCode
        #[arg(long = "auto-launch")]
        auto_launch: bool,

        /// 重启 OpenCode 调试模式后再检查
        #[arg(long = "restart")]
        restart: bool,
    },

    /// 重启 OpenCode 调试模式
    Restart,

    /// 显示调试模式启动说明和配置信息
    Debug,

    /// 显示最近消息历史
    History {
        /// 显示条数
        #[arg(short = 'n', long = "count", default_value = "10")]
        count: usize,
    },

    /// 管理消息模板
    #[command(subcommand)]
    Template(TemplateCommand),

    /// 新建会话
    New {
        /// 会话标题（可选）
        #[arg(short = 't', long = "title")]
        title: Option<String>,

        /// 工作目录
        #[arg(short = 'd', long = "directory")]
        directory: Option<String>,
    },

    /// 列出所有会话
    Sessions {
        /// 工作目录过滤
        #[arg(short = 'd', long = "directory")]
        directory: Option<String>,
    },
}

#[derive(Subcommand)]
enum TemplateCommand {
    /// 列出所有模板
    List,
    /// 添加模板
    Add {
        /// 模板名称
        name: String,
        /// 模板消息内容
        message: String,
        /// 模板描述
        #[arg(short = 'd', long = "description")]
        description: Option<String>,
    },
    /// 删除模板
    Remove {
        /// 模板名称
        name: String,
    },
}

#[tokio::main]
async fn main() -> Result<()> {
    // Shortcut: "oc 消息内容" → "oc send --wait 消息内容"
    let args: Vec<String> = std::env::args().collect();
    let known_subcommands = ["send", "read", "status", "restart", "debug", "history", "template", "help", "new", "sessions"];
    let has_subcommand = args.iter().skip(1).any(|a| known_subcommands.contains(&a.as_str()));
    let non_flag_count = args.iter().skip(1).filter(|a| !a.starts_with('-')).count();
    let is_shortcut = !has_subcommand && non_flag_count > 0;

    let cli = if is_shortcut {
        // Insert `send --wait --new` before original args; clap will handle all flags
        let modified: Vec<String> = std::iter::once(args[0].clone())
            .chain(std::iter::once("send".into()))
            .chain(std::iter::once("--wait".into()))
            .chain(std::iter::once("--new".into()))
            .chain(args.iter().skip(1).cloned())
            .collect();
        Cli::parse_from(&modified)
    } else {
        Cli::parse()
    };

    let level = match cli.verbose {
        0 => "error",
        1 => "info",
        _ => "debug",
    };
    tracing_subscriber::fmt()
        .with_env_filter(format!("opencode_sender={}", level))
        .with_target(false)
        .init();

    match cli.command {
        Command::Send {
            message,
            stdin,
            file,
            target,
            auto_launch,
            restart,
            retries,
            template,
            wait,
            timeout,
            new_session,
        } => cmd_send(message, stdin, file, target, auto_launch, restart, retries, template, wait, timeout, new_session).await?,
        Command::Read { last, target } => cmd_read(last, target).await?,
        Command::Status { auto_launch, restart } => cmd_status(auto_launch, restart).await?,
        Command::Restart => cmd_restart().await?,
        Command::Debug => cmd_debug().await?,
        Command::History { count } => cmd_history(count).await?,
        Command::Template(cmd) => cmd_template(cmd).await?,
        Command::New { title, directory } => cmd_new(title, directory).await?,
        Command::Sessions { directory } => cmd_sessions(directory).await?,
    }

    Ok(())
}

async fn cmd_send(
    message: Option<String>,
    stdin: bool,
    file: Option<String>,
    target: Option<String>,
    auto_launch: bool,
    restart: bool,
    retries: Option<u32>,
    template: Option<String>,
    wait: bool,
    timeout: u64,
    new_session: bool,
) -> Result<()> {
    let cfg = config::load()?;

    // 如果指定了 --new（或快捷方式自动添加），先处理启动和创建新会话
    if new_session {
        // 先处理 auto_launch / restart
        let host = &cfg.connection.host;
        let port = if restart {
            eprintln!("[i] 正在重启 OpenCode...");
            sender::restart_opencode(&cfg)?.unwrap_or(cfg.connection.port)
        } else if auto_launch {
            sender::launch_opencode(&cfg)?.unwrap_or_else(|| {
                let cached = config::load_discovered_port();
                if let Some(p) = cached {
                    if sender::is_port_open(host, p) { return p; }
                    config::clear_discovered_port();
                }
                cfg.connection.port
            })
        } else {
            let cached = config::load_discovered_port();
            if let Some(p) = cached {
                if sender::is_port_open(host, p) { p } else {
                    config::clear_discovered_port();
                    cfg.connection.port
                }
            } else {
                cfg.connection.port
            }
        };

        if !sender::is_port_open(host, port) {
            eprintln!("[FAIL] OpenCode 未连接，无法创建新会话（请先运行 oc restart 或 oc send --auto-launch）");
            std::process::exit(1);
        }

        match sidecar::resolve_sidecar_info(host, port).await {
            Ok(info) => {
                let default_dir = std::env::var("OPENCODE_DEFAULT_DIRECTORY").ok();
                match sidecar::create_session(&info, None, default_dir.as_deref()).await {
                    Ok(session) => {
                        config::save_active_session_id(&session.id);
                        tracing::info!("已创建新会话: {}", session.title);
                    }
                    Err(e) => {
                        eprintln!("[FAIL] 创建新会话失败: {e}");
                        std::process::exit(1);
                    }
                }
            }
            Err(e) => {
                tracing::warn!("无法获取 sidecar 信息 ({}), 将使用现有会话", e);
            }
        }
    }

    let msg = if let Some(tpl_name) = template {
        let templates = storage::list_templates()?;
        let tpl = templates.get(&tpl_name)
            .ok_or_else(|| anyhow::anyhow!("Template '{tpl_name}' not found"))?;
        tpl.message.clone()
    } else if let Some(path) = file {
        read_file_any_encoding(&path)?
    } else if stdin || message.is_none() && !atty::is(atty::Stream::Stdin) {
        let mut buf = String::new();
        std::io::stdin().read_to_string(&mut buf)?;
        buf.trim().to_string()
    } else if let Some(m) = message {
        m
    } else {
        anyhow::bail!("请提供消息内容。使用: oc send <消息> 或 oc send --stdin 或 oc send --file <路径>");
    };

    if msg.is_empty() {
        anyhow::bail!("消息内容不能为空");
    }

    // 优先使用 sidecar API（如果有活跃会话 ID）
    let active_session_id = config::load_active_session_id();
    if let Some(ref sid) = active_session_id {
        let host = &cfg.connection.host;
        let port = {
            let cached = config::load_discovered_port();
            if let Some(p) = cached {
                if sender::is_port_open(host, p) { p } else {
                    config::clear_discovered_port();
                    cfg.connection.port
                }
            } else {
                cfg.connection.port
            }
        };

        if sender::is_port_open(host, port) {
            // 重试 sidecar 最多 3 次（带退避），避免因瞬时故障回退到 CDP
            let mut last_err: Option<anyhow::Error> = None;
            for attempt in 1..=3 {
                match sidecar::resolve_sidecar_info(host, port).await {
                    Ok(info) => {
                        let result: Result<String> = if wait {
                            sender::send_and_wait_via_sidecar(&msg, sid, &info, timeout).await
                        } else {
                            sender::send_message_via_sidecar(&msg, sid, &info).await
                        };
                        match result {
                            Ok(content) => {
                                if wait {
                                    println!("{content}");
                                } else {
                                    eprintln!("[OK] {content}");
                                }
                                let _ = storage::append_history(&msg, "发送成功", if wait { Some(&content) } else { None });
                                return Ok(());
                            }
                            Err(e) => {
                                last_err = Some(e);
                                if attempt < 3 {
                                    let delay = std::time::Duration::from_millis(500 * attempt as u64);
                                    tracing::warn!(
                                        "Sidecar send attempt {}/3 failed ({}), retrying in {:?}...",
                                        attempt, last_err.as_ref().unwrap(), delay
                                    );
                                    tokio::time::sleep(delay).await;
                                }
                            }
                        }
                    }
                    Err(e) => {
                        last_err = Some(e);
                        if attempt < 3 {
                            let delay = std::time::Duration::from_millis(500 * attempt as u64);
                            tracing::warn!(
                                "Sidecar resolve attempt {}/3 failed ({}), retrying in {:?}...",
                                attempt, last_err.as_ref().unwrap(), delay
                            );
                            tokio::time::sleep(delay).await;
                        }
                    }
                }
            }
            // 所有 sidecar 重试均失败，回退到 CDP
            tracing::warn!(
                "All sidecar attempts failed ({}), falling back to CDP",
                last_err.as_ref().map(|e| e.to_string()).unwrap_or_default()
            );
        }
    }

    // 回退：使用 CDP 方式
    if wait {
        let discovered_port = if restart {
            eprintln!("[i] 正在重启 OpenCode...");
            sender::restart_opencode(&cfg)?
        } else if auto_launch {
            sender::launch_opencode(&cfg)?
        } else {
            None
        };

        match sender::send_and_wait(&msg, &cfg, target.as_deref(), retries.unwrap_or(0), discovered_port, timeout).await {
            Ok(content) => {
                println!("{content}");
                let _ = storage::append_history(&msg, "发送成功", Some(&content));
                Ok(())
            }
            Err(e) => {
                eprintln!("[FAIL] {e}");
                std::process::exit(1);
            }
        }
    } else {
        let discovered_port = if restart {
            eprintln!("[i] 正在重启 OpenCode...");
            sender::restart_opencode(&cfg)?
        } else if auto_launch {
            sender::launch_opencode(&cfg)?
        } else {
            None
        };

        if discovered_port.is_some() {
            tokio::time::sleep(std::time::Duration::from_secs(1)).await;
        }

        match sender::send_message(&msg, &cfg, target.as_deref(), retries.unwrap_or(0), discovered_port).await {
            Ok(result) => {
                eprintln!("[OK] {result}");
                let _ = storage::append_history(&msg, "发送成功", None);
                Ok(())
            }
            Err(e) => {
                eprintln!("[FAIL] {e}");
                std::process::exit(1);
            }
        }
    }
}

async fn cmd_read(last: bool, target: Option<String>) -> Result<()> {
    let cfg = config::load()?;
    let host = &cfg.connection.host;

    let port = {
        let cached = config::load_discovered_port();
        if let Some(p) = cached {
            if sender::is_port_open(host, p) {
                p
            } else {
                config::clear_discovered_port();
                cfg.connection.port
            }
        } else {
            cfg.connection.port
        }
    };

    if !sender::is_port_open(host, port) {
        eprintln!("[FAIL] OpenCode 未连接（请先运行 oc restart 或 oc send --auto-launch）");
        std::process::exit(1);
    }

    // 优先使用 sidecar API（如果有活跃会话 ID）
    if let Some(ref sid) = config::load_active_session_id() {
        match sidecar::resolve_sidecar_info(host, port).await {
            Ok(info) => {
                match sender::read_chat_via_sidecar(sid, &info).await {
                    Ok(content) => {
                        if last {
                            println!("{}", sender::extract_last_assistant_reply(&content));
                        } else {
                            println!("{content}");
                        }
                        return Ok(());
                    }
                    Err(e) => {
                        tracing::warn!("Sidecar read failed ({}), falling back to CDP", e);
                    }
                }
            }
            Err(e) => {
                tracing::warn!("Failed to resolve sidecar info for read ({}), falling back to CDP", e);
            }
        }
    }

    // 回退：使用 CDP 方式
    match sender::read_chat(host, port, target.as_deref()).await {
        Ok(content) => {
            if last {
                println!("{}", sender::extract_last_assistant_reply(&content));
            } else {
                println!("{content}");
            }
            Ok(())
        }
        Err(e) => {
            eprintln!("[FAIL] {e}");
            std::process::exit(1);
        }
    }
}

async fn cmd_status(auto_launch: bool, restart: bool) -> Result<()> {
    let cfg = config::load()?;
    let host = &cfg.connection.host;

    let discovered_port = if restart {
        eprintln!("[i] 正在重启 OpenCode...");
        sender::restart_opencode(&cfg)?
    } else if auto_launch {
        sender::launch_opencode(&cfg)?
    } else {
        None
    };

    let port = match discovered_port {
        Some(p) => p,
        None => {
            // 优先检查缓存的实际端口
            let cached = config::load_discovered_port();
            if let Some(p) = cached {
                if sender::is_port_open(host, p) {
                    p
                } else {
                    config::clear_discovered_port();
                    sender::discover_cdp_port(host, cfg.connection.port).await.unwrap_or(cfg.connection.port)
                }
            } else {
                sender::discover_cdp_port(host, cfg.connection.port).await.unwrap_or(cfg.connection.port)
            }
        }
    };

    if sender::is_port_open(host, port) {
        eprintln!("[OK] OpenCode 端口 {port} 已开放");
        Ok(())
    } else {
        eprintln!(
            "[FAIL] OpenCode 未连接（请先运行 oc restart 或 oc send --auto-launch）",
        );
        std::process::exit(1);
    }
}

async fn cmd_restart() -> Result<()> {
    let cfg = config::load()?;
    eprintln!("[i] 正在重启 OpenCode 调试模式...");
    let port = sender::restart_opencode(&cfg)?;
    // restart_opencode 成功时一定返回 Some(port)
    let port = port.unwrap();
    eprintln!("[OK] OpenCode 已重启，DevTools 端口 {port}");
    Ok(())
}

async fn cmd_debug() -> Result<()> {
    let cfg = config::load()?;
    let port = cfg.connection.port;
    let path = &cfg.launch.path;

    eprintln!("Start OpenCode in debug mode:\n");
    eprintln!("  Method 1: Double-click the batch file in the project folder\n");
    eprintln!("  Method 2: Run in terminal:");
    eprintln!("    start \"\" \"{path}\" --remote-debugging-port={port}\n");
    eprintln!("  Method 3: Auto-launch on send/status:");
    eprintln!("    oc send --auto-launch <message>\n");
    eprintln!("Configuration:");
    eprintln!("  Config file:  ~/.opencode/config.json");
    eprintln!("  History file: ~/.opencode/history.jsonl");
    eprintln!("  Templates dir: ~/.opencode/templates/");
    eprintln!();
    eprintln!("Environment variables (override config.json):");
    eprintln!("  OPENCODE_HOST              (default: 127.0.0.1)");
    eprintln!("  OPENCODE_PORT              (default: {port})");
    eprintln!("  OPENCODE_PATH              (path to OpenCode.exe)");
    eprintln!("  OPENCODE_DEFAULT_DIRECTORY (default working directory for new sessions)");
    eprintln!();
    eprintln!("Keep the OpenCode window open after starting.");
    Ok(())
}

async fn cmd_history(count: usize) -> Result<()> {
    let entries = storage::get_recent_history(count)?;
    if entries.is_empty() {
        eprintln!("No history found.");
        return Ok(());
    }
    for entry in entries.iter().rev() {
        let time = entry.time.as_deref().unwrap_or("?");
        let msg = entry.message.as_deref().unwrap_or("");
        let result = entry.result.as_deref().unwrap_or("");
        let status = if result == "发送成功" { "[OK]" } else { "[FAIL]" };
        let truncated: String = msg.chars().take(50).collect();
        let suffix = if msg.len() > 50 { "..." } else { "" };
        eprintln!("  {time} {status} {truncated}{suffix}");
        if let Some(resp) = &entry.response {
            if !resp.is_empty() {
                let r: String = resp.chars().take(80).collect();
                let rs = if resp.len() > 80 { "..." } else { "" };
                eprintln!("          Reply: {r}{rs}");
            }
        }
    }
    Ok(())
}

async fn cmd_template(cmd: TemplateCommand) -> Result<()> {
    match cmd {
        TemplateCommand::List => {
            let templates = storage::list_templates()?;
            if templates.is_empty() {
                eprintln!("No templates found.");
                eprintln!("Add one: oc template add <name> <message>");
            } else {
                for (name, tpl) in &templates {
                    let desc = tpl.description.as_deref().unwrap_or(name);
                    let msg = &tpl.message;
                    let truncated: String = msg.chars().take(60).collect();
                    let suffix = if msg.len() > 60 { "..." } else { "" };
                    eprintln!("  {name}: {desc}");
                    eprintln!("      {truncated}{suffix}");
                }
            }
        }
        TemplateCommand::Add { name, message, description } => {
            storage::add_template(&name, &message, description.as_deref())?;
            eprintln!("[OK] Template '{name}' added");
        }
        TemplateCommand::Remove { name } => {
            storage::remove_template(&name)?;
            eprintln!("[OK] Template '{name}' removed");
        }
    }
    Ok(())
}

async fn cmd_new(title: Option<String>, directory: Option<String>) -> Result<()> {
    let cfg = config::load()?;
    let host = &cfg.connection.host;

    let port = {
        let cached = config::load_discovered_port();
        if let Some(p) = cached {
            if sender::is_port_open(host, p) { p } else {
                config::clear_discovered_port();
                cfg.connection.port
            }
        } else {
            cfg.connection.port
        }
    };

    if !sender::is_port_open(host, port) {
        eprintln!("[FAIL] OpenCode 未连接（请先运行 oc restart 或 oc send --auto-launch）");
        std::process::exit(1);
    }

    let info = match sidecar::resolve_sidecar_info(host, port).await {
        Ok(info) => info,
        Err(e) => {
            eprintln!("[FAIL] 获取 sidecar 连接信息失败: {e}");
            std::process::exit(1);
        }
    };

    match sidecar::create_session(&info, title.as_deref(), directory.as_deref()).await {
        Ok(session) => {
            // 保存为活跃会话，后续 oc send/oc read 将自动使用此会话
            config::save_active_session_id(&session.id);
            println!("[OK] 已创建会话:");
            println!("  ID:     {}", session.id);
            println!("  Title:  {}", session.title);
            if let Some(dir) = &session.directory {
                println!("  Dir:    {dir}");
            }
        }
        Err(e) => {
            eprintln!("[FAIL] 创建会话失败: {e}");
            std::process::exit(1);
        }
    }

    Ok(())
}

async fn cmd_sessions(directory: Option<String>) -> Result<()> {
    let cfg = config::load()?;
    let host = &cfg.connection.host;

    let port = {
        let cached = config::load_discovered_port();
        if let Some(p) = cached {
            if sender::is_port_open(host, p) { p } else {
                config::clear_discovered_port();
                cfg.connection.port
            }
        } else {
            cfg.connection.port
        }
    };

    if !sender::is_port_open(host, port) {
        eprintln!("[FAIL] OpenCode 未连接（请先运行 oc restart 或 oc send --auto-launch）");
        std::process::exit(1);
    }

    let info = match sidecar::resolve_sidecar_info(host, port).await {
        Ok(info) => info,
        Err(e) => {
            eprintln!("[FAIL] 获取 sidecar 连接信息失败: {e}");
            std::process::exit(1);
        }
    };

    match sidecar::list_sessions(&info, directory.as_deref()).await {
        Ok(sessions) => {
            if sessions.is_empty() {
                eprintln!("(empty)");
                return Ok(());
            }
            for s in &sessions {
                let time_str = s.time.as_ref()
                    .and_then(|t| t.updated.or(t.created))
                    .map(|ts| {
                        // 毫秒时间戳 → 本地时间
                        let secs = ts / 1000;
                        let nanos = ((ts % 1000) * 1_000_000) as u32;
                        if let Some(dt) = std::time::UNIX_EPOCH.checked_add(std::time::Duration::new(secs as u64, nanos)) {
                            let d = chrono_like(dt);
                            return d;
                        }
                        ts.to_string()
                    })
                    .unwrap_or_else(|| "?".into());

                let mut info_parts = Vec::new();
                if let Some(dir) = &s.directory {
                    info_parts.push(dir.clone());
                }
                if let Some(ref slug) = s.slug {
                    if !info_parts.contains(slug) {
                        info_parts.push(slug.clone());
                    }
                }

                println!("{}  {}  {}", s.id, s.title, time_str);
                if !info_parts.is_empty() {
                    println!("         {}", info_parts.join(" | "));
                }
            }
            eprintln!("({} sessions)", sessions.len());
        }
        Err(e) => {
            eprintln!("[FAIL] 获取会话列表失败: {e}");
            std::process::exit(1);
        }
    }

    Ok(())
}

/// Simple timestamp to readable date string (UTC+8).
fn chrono_like(dt: std::time::SystemTime) -> String {
    // Add 8 hours for UTC+8
    let adjusted = dt + std::time::Duration::from_secs(8 * 3600);
    let total_secs = adjusted.duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_secs();
    let days_since_epoch = total_secs / 86400;
    let secs_in_day = total_secs % 86400;
    let hours = secs_in_day / 3600;
    let minutes = (secs_in_day % 3600) / 60;

    // 简单的公历日期计算 (1970-01-01 = day 0)
    let (y, m, d) = days_to_date(days_since_epoch as i64);

    format!("{y}-{m:02}-{d:02} {hours:02}:{minutes:02}")
}

fn days_to_date(mut days: i64) -> (i64, u32, u32) {
    let mut year = 1970i64;
    loop {
        let days_in_year = if is_leap(year) { 366 } else { 365 };
        if days < days_in_year { break; }
        days -= days_in_year;
        year += 1;
    }
    let month_days = if is_leap(year) {
        [31, 29, 31, 30, 31, 30, 31, 31, 30, 31, 30, 31]
    } else {
        [31, 28, 31, 30, 31, 30, 31, 31, 30, 31, 30, 31]
    };
    let mut month = 0u32;
    for (i, &md) in month_days.iter().enumerate() {
        if days < md as i64 {
            month = i as u32 + 1;
            break;
        }
        days -= md as i64;
    }
    (year, month, days as u32 + 1)
}

fn is_leap(year: i64) -> bool {
    (year % 4 == 0 && year % 100 != 0) || (year % 400 == 0)
}

/// Read a file with automatic encoding detection via BOM.
/// Supports UTF-8, UTF-16 LE (PowerShell default), UTF-16 BE.
/// Falls back to UTF-8 if no BOM is present.
fn read_file_any_encoding(path: &str) -> Result<String> {
    let raw = std::fs::read(path)
        .with_context(|| format!("读取文件失败: {path}"))?;
    if raw.is_empty() {
        return Ok(String::new());
    }
    // UTF-16 LE BOM: FF FE
    if raw.len() >= 2 && raw[0] == 0xFF && raw[1] == 0xFE {
        let u16s: Vec<u16> = raw[2..]
            .chunks_exact(2)
            .map(|c| u16::from_le_bytes([c[0], c[1]]))
            .collect();
        String::from_utf16(&u16s)
            .map(|s| s.trim().to_string())
            .with_context(|| format!("文件不是有效的 UTF-16 LE: {path}\n提示: 在 PowerShell 中使用 [System.IO.File]::WriteAllText 或 -Encoding UTF8"))
    }
    // UTF-16 BE BOM: FE FF
    else if raw.len() >= 2 && raw[0] == 0xFE && raw[1] == 0xFF {
        let u16s: Vec<u16> = raw[2..]
            .chunks_exact(2)
            .map(|c| u16::from_be_bytes([c[0], c[1]]))
            .collect();
        String::from_utf16(&u16s)
            .map(|s| s.trim().to_string())
            .with_context(|| format!("文件不是有效的 UTF-16 BE: {path}"))
    }
    // UTF-8 BOM: EF BB BF (skip it)
    else if raw.len() >= 3 && raw[0] == 0xEF && raw[1] == 0xBB && raw[2] == 0xBF {
        String::from_utf8(raw[3..].to_vec())
            .map(|s| s.trim().to_string())
            .with_context(|| format!("文件不是有效的 UTF-8 (含BOM): {path}"))
    }
    // No BOM — assume UTF-8
    else {
        String::from_utf8(raw)
            .map(|s| s.trim().to_string())
            .with_context(|| format!("文件不是有效的 UTF-8: {path}\n提示: 确保文件编码为 UTF-8，或在 PowerShell 中使用 [System.IO.File]::WriteAllText 代替 Set-Content"))
    }
}
