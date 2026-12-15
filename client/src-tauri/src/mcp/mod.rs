//! 内置 MCP（Model Context Protocol）服务端与本地凭据管理命令行入口（`airhand mcp ...`）。
//!
//! 必须在 `single_instance::acquire()` 与临时目录/虚拟音频清扫之前分支退出，以便与正在后台运行的
//! `Airhand.app` / Windows 托盘与服务零冲突并存。

pub mod human;
pub mod keys;
pub mod schema;
pub mod session;
pub mod store;
pub mod tools;

use std::io::{BufRead, BufReader, Write};
use std::sync::Arc;

use anyhow::{Context, Result, bail};
use serde_json::{Value, json};
use tracing_subscriber::EnvFilter;

use session::McpManager;

const DEFAULT_PROTOCOL_VERSION: &str = "2024-11-05";

/// 检查命令行是否为 `airhand mcp ...`（或 `--mcp`）。若是则执行并返回退出码，否则返回 `None` 走常规 GUI 启动。
pub fn cli() -> Option<i32> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let first = args.first()?.as_str();
    if first != "mcp" && first != "--mcp" {
        return None;
    }

    let sub = args.get(1).map(String::as_str);
    let rest = if args.len() > 2 { &args[2..] } else { &[] };

    let outcome = match sub {
        None | Some("serve") => serve_entry(),
        Some("set-unlock") => cmd_set_unlock(rest),
        Some("clear-unlock") => cmd_clear_unlock(rest),
        Some("list-devices") => cmd_list_devices(),
        Some("--help" | "-h" | "help") => {
            cli_println(usage_text());
            Ok(())
        }
        Some(other) => Err(anyhow::anyhow!(
            "unknown `airhand mcp` subcommand {other:?}\n\n{}",
            usage_text()
        )),
    };

    match outcome {
        Ok(()) => Some(0),
        Err(e) => {
            cli_eprintln(&format!("airhand mcp error: {e:#}"));
            Some(1)
        }
    }
}

fn usage_text() -> &'static str {
    "Usage:
  airhand mcp [serve]                  Run stdio JSON-RPC 2.0 MCP server
  airhand mcp list-devices             List paired devices (including local self) and unlock status
  airhand mcp set-unlock <device>      Prompt (echo-off) and store OS unlock PIN/password in local Keychain (use `self` for this computer)
  airhand mcp set-unlock <device> --stdin
                                       Read unlock PIN/password from stdin (one line)
  airhand mcp clear-unlock <device>    Delete stored unlock PIN/password from local Keychain (use `self` for this computer)"
}

fn cli_println(msg: &str) {
    #[cfg(windows)]
    attach_parent_console_once();
    let mut out = std::io::stdout().lock();
    if writeln!(out, "{msg}").is_ok() && out.flush().is_ok() {
        return;
    }
    #[cfg(windows)]
    if let Ok(mut con) = std::fs::OpenOptions::new().write(true).open("CONOUT$") {
        let _ = writeln!(con, "{msg}");
    }
}

fn cli_eprintln(msg: &str) {
    #[cfg(windows)]
    attach_parent_console_once();
    let mut err = std::io::stderr().lock();
    if writeln!(err, "{msg}").is_ok() && err.flush().is_ok() {
        return;
    }
    #[cfg(windows)]
    if let Ok(mut con) = std::fs::OpenOptions::new().write(true).open("CONOUT$") {
        let _ = writeln!(con, "{msg}");
    }
}

#[cfg(windows)]
fn attach_parent_console_once() {
    use std::sync::Once;
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        #[link(name = "kernel32")]
        unsafe extern "system" {
            fn AttachConsole(dwProcessId: u32) -> i32;
        }
        unsafe {
            let _ = AttachConsole(u32::MAX);
        }
    });
}

fn resolve_device_code(target: &str) -> Result<(String, String)> {
    match session::resolve_target_offline(target) {
        Ok(session::ResolvedTarget::SavedRemote { dev, .. }) => {
            let label = dev.alias.unwrap_or(dev.name);
            return Ok((dev.code, label));
        }
        Ok(session::ResolvedTarget::LocalSelf(local)) => {
            let label = local
                .saved_prefs
                .and_then(|d| d.alias)
                .filter(|a| !a.is_empty())
                .unwrap_or_else(|| {
                    if local.hostname.is_empty() {
                        "local self".to_string()
                    } else {
                        local.hostname
                    }
                });
            return Ok((local.code, label));
        }
        Err(_) => {}
    }
    let digits: String = target.chars().filter(|c| c.is_ascii_digit()).collect();
    if crate::devices::valid_code(&digits) {
        return Ok((digits.clone(), digits));
    }
    bail!(
        "no saved device matched {target:?} (and it is not `self` or a valid 6-digit control code); run `airhand mcp list-devices` first"
    )
}

fn cmd_set_unlock(args: &[String]) -> Result<()> {
    let mut from_stdin = false;
    let mut target: Option<&str> = None;
    for a in args {
        if a == "--stdin" {
            from_stdin = true;
        } else if !a.starts_with('-') && target.is_none() {
            target = Some(a.as_str());
        } else {
            bail!("unexpected argument {a:?}\n\n{}", usage_text());
        }
    }
    let target = target.ok_or_else(|| anyhow::anyhow!("missing <device>\n\n{}", usage_text()))?;
    let (code, label) = resolve_device_code(target)?;
    let prompt = format!("Enter OS login PIN / password for {label} ({code}): ");
    let secret = store::read_secret_interactive(&prompt, from_stdin)?;
    store::save_unlock_secret(&code, &secret)?;
    cli_println(&format!(
        "Saved local unlock credential for {label} ({code}) in OS credential store."
    ));
    Ok(())
}

fn cmd_clear_unlock(args: &[String]) -> Result<()> {
    let target = args
        .first()
        .ok_or_else(|| anyhow::anyhow!("missing <device>\n\n{}", usage_text()))?;
    let (code, label) = resolve_device_code(target)?;
    let existed = store::delete_unlock_secret(&code)?;
    if existed {
        cli_println(&format!(
            "Removed local unlock credential for {label} ({code})."
        ));
    } else {
        cli_println(&format!(
            "No local unlock credential was stored for {label} ({code})."
        ));
    }
    Ok(())
}

fn cmd_list_devices() -> Result<()> {
    let devices = crate::devices::load();
    let local_self = session::load_local_self_offline(None);
    let list = session::build_device_entries(devices, local_self, &[]);
    cli_println(&serde_json::to_string_pretty(&list)?);
    Ok(())
}

fn init_stderr_logging() {
    let filter = EnvFilter::try_from_env("AIRHAND_LOG").unwrap_or_else(|_| EnvFilter::new("warn"));
    let _ = tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_writer(std::io::stderr)
        .with_ansi(false)
        .try_init();
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Framing {
    Newline,
    ContentLength,
}

fn read_rpc_message<R: BufRead>(reader: &mut R) -> Result<Option<(Value, Framing)>> {
    let mut line = String::new();
    loop {
        line.clear();
        let n = reader.read_line(&mut line)?;
        if n == 0 {
            return Ok(None);
        }
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if let Some(rest) = trimmed
            .strip_prefix("Content-Length:")
            .or_else(|| trimmed.strip_prefix("content-length:"))
        {
            let len: usize = rest
                .trim()
                .parse()
                .context("invalid Content-Length header")?;
            if len > 4 * 1024 * 1024 {
                bail!("MCP frame exceeds 4 MiB safety limit ({len} bytes)");
            }
            // Drain remaining header lines up to blank separator
            loop {
                line.clear();
                let hn = reader.read_line(&mut line)?;
                if hn == 0 {
                    return Ok(None);
                }
                if line.trim().is_empty() {
                    break;
                }
            }
            let mut body = vec![0u8; len];
            reader.read_exact(&mut body)?;
            let val: Value =
                serde_json::from_slice(&body).context("parsing Content-Length JSON-RPC body")?;
            return Ok(Some((val, Framing::ContentLength)));
        }

        let val: Value = serde_json::from_str(trimmed).context("parsing line JSON-RPC message")?;
        return Ok(Some((val, Framing::Newline)));
    }
}

fn write_rpc_message<W: Write>(writer: &mut W, msg: &Value, framing: Framing) -> Result<()> {
    let payload = serde_json::to_vec(msg)?;
    match framing {
        Framing::Newline => {
            writer.write_all(&payload)?;
            writer.write_all(b"\n")?;
        }
        Framing::ContentLength => {
            write!(writer, "Content-Length: {}\r\n\r\n", payload.len())?;
            writer.write_all(&payload)?;
        }
    }
    writer.flush()?;
    Ok(())
}

pub async fn handle_rpc_value(mgr: &Arc<McpManager>, req: Value) -> Option<Value> {
    let id = req.get("id").cloned();
    let method = req.get("method").and_then(Value::as_str).unwrap_or("");

    // Notifications have no `id` and expect no reply
    if id.is_none() {
        return None;
    }
    let id = id.unwrap_or(Value::Null);

    match method {
        "initialize" => {
            let client_ver = req
                .pointer("/params/protocolVersion")
                .and_then(Value::as_str)
                .unwrap_or(DEFAULT_PROTOCOL_VERSION);
            let negotiated = match client_ver {
                "2024-11-05" | "2025-03-26" | "2025-06-18" => client_ver,
                _ => DEFAULT_PROTOCOL_VERSION,
            };
            Some(json!({
                "jsonrpc": "2.0",
                "id": id,
                "result": {
                    "protocolVersion": negotiated,
                    "capabilities": {
                        "tools": {}
                    },
                    "serverInfo": {
                        "name": "airhand-mcp",
                        "version": env!("CARGO_PKG_VERSION")
                    },
                    "instructions": "Use airhand_list_devices to inspect paired computers. If offline, call airhand_wake first. Call airhand_connect (defaults to privacy black screen + muted host speakers). If system_status.locked is true, call airhand_unlock. Use airhand_windows to locate/focus apps like WeChat/Weixin, airhand_screenshot to obtain an observation_id, airhand_action for clicks/hotkeys/text, and airhand_clipboard_set to paste text or local files."
                }
            }))
        }
        "ping" => Some(json!({
            "jsonrpc": "2.0",
            "id": id,
            "result": {}
        })),
        "resources/list" => Some(json!({
            "jsonrpc": "2.0",
            "id": id,
            "result": { "resources": [] }
        })),
        "prompts/list" => Some(json!({
            "jsonrpc": "2.0",
            "id": id,
            "result": { "prompts": [] }
        })),
        "tools/list" => Some(json!({
            "jsonrpc": "2.0",
            "id": id,
            "result": {
                "tools": schema::tool_definitions()
            }
        })),
        "tools/call" => {
            let Some(name) = req.pointer("/params/name").and_then(Value::as_str) else {
                return Some(json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "error": {
                        "code": -32602,
                        "message": "missing tool `name` in params"
                    }
                }));
            };
            let known = schema::tool_definitions()
                .as_array()
                .is_some_and(|arr| arr.iter().any(|t| t.get("name").and_then(Value::as_str) == Some(name)));
            if !known {
                return Some(json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "error": {
                        "code": -32602,
                        "message": format!("unknown tool: {name}")
                    }
                }));
            }
            let arguments = req
                .pointer("/params/arguments")
                .cloned()
                .unwrap_or_else(|| json!({}));
            match tools::dispatch_tool(mgr, name, arguments).await {
                Ok(res) => Some(json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "result": res
                })),
                Err(e) => Some(json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "result": {
                        "content": [{
                            "type": "text",
                            "text": format!("{e:#}")
                        }],
                        "isError": true
                    }
                })),
            }
        }
        other => Some(json!({
            "jsonrpc": "2.0",
            "id": id,
            "error": {
                "code": -32601,
                "message": format!("method not found: {other}")
            }
        })),
    }
}

fn serve_entry() -> Result<()> {
    init_stderr_logging();
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .context("building Tokio runtime for MCP server")?;

    let mgr = Arc::new(McpManager::default());
    let stdin = std::io::stdin();
    let mut reader = BufReader::new(stdin.lock());
    let stdout = std::io::stdout();
    let mut writer = stdout.lock();

    while let Some((req, framing)) = read_rpc_message(&mut reader)? {
        if let Some(resp) = rt.block_on(handle_rpc_value(&mgr, req)) {
            write_rpc_message(&mut writer, &resp, framing)?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    #[tokio::test]
    async fn initialize_and_tools_list_contract() {
        let mgr = Arc::new(McpManager::default());
        let init_resp = handle_rpc_value(
            &mgr,
            json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "initialize",
                "params": { "protocolVersion": "2025-03-26" }
            }),
        )
        .await
        .expect("initialize reply");
        assert_eq!(init_resp["result"]["protocolVersion"], "2025-03-26");
        assert_eq!(init_resp["result"]["serverInfo"]["name"], "airhand-mcp");

        // Notifications must return None
        let notif = handle_rpc_value(
            &mgr,
            json!({
                "jsonrpc": "2.0",
                "method": "notifications/initialized"
            }),
        )
        .await;
        assert!(notif.is_none());

        let list_resp = handle_rpc_value(
            &mgr,
            json!({
                "jsonrpc": "2.0",
                "id": 2,
                "method": "tools/list"
            }),
        )
        .await
        .expect("tools/list reply");
        let tools = list_resp["result"]["tools"]
            .as_array()
            .expect("tools array");
        assert_eq!(tools.len(), 14);
        let names: Vec<&str> = tools
            .iter()
            .map(|t| t["name"].as_str().unwrap())
            .collect();
        assert!(names.contains(&"airhand_annotate"));
        assert!(names.contains(&"airhand_ui_tree"));
        for t in tools {
            assert!(t["name"].as_str().unwrap().starts_with("airhand_"));
            assert_eq!(t["inputSchema"]["type"], "object");
        }
    }

    #[test]
    fn framing_supports_both_newline_and_content_length() {
        let mut buf = Vec::new();
        let msg = json!({"jsonrpc": "2.0", "id": 7, "result": {"ok": true}});
        write_rpc_message(&mut buf, &msg, Framing::Newline).unwrap();
        write_rpc_message(&mut buf, &msg, Framing::ContentLength).unwrap();

        let mut cursor = Cursor::new(buf);
        let (m1, f1) = read_rpc_message(&mut cursor).unwrap().unwrap();
        assert_eq!(f1, Framing::Newline);
        assert_eq!(m1, msg);

        let (m2, f2) = read_rpc_message(&mut cursor).unwrap().unwrap();
        assert_eq!(f2, Framing::ContentLength);
        assert_eq!(m2, msg);

        assert!(read_rpc_message(&mut cursor).unwrap().is_none());
    }
}
