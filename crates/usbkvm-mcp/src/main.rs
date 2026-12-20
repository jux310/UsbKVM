//! MCP server for UsbKVM: runs on the agent's machine and talks to the UsbKVM agent API
//! (`/api/agent/v1`) over HTTP(S). Transport: stdio (newline-delimited JSON-RPC 2.0).

mod api;
mod tools;

use std::io::{BufRead, Write};
use std::sync::{Arc, Mutex};

use serde_json::{Value, json};

const PROTOCOL_VERSIONS: &[&str] = &["2025-06-18", "2025-03-26", "2024-11-05"];

const USAGE: &str = "usage: usbkvm-mcp [--url URL] [--insecure] [--max-width 16-1920] [--read-only]

MCP server (stdio) for a UsbKVM device.
  --url URL         UsbKVM base URL (env USBKVM_URL, default https://usbkvm.local)
  --insecure        accept a self-signed TLS certificate (env USBKVM_INSECURE=1)
  --max-width N     default screenshot width, 16-1920 (env USBKVM_MAX_WIDTH, default 1280)
  --read-only       only the screenshot, zoom, wait and info tools (env USBKVM_READ_ONLY=1)
The password set in the web UI, if any, is read from USBKVM_PASSWORD only (a command
line is visible to every local user).";

fn env_flag(name: &str) -> bool {
    matches!(std::env::var(name).unwrap_or_default().trim().to_ascii_lowercase().as_str(), "1" | "true" | "yes" | "on")
}

fn max_width(value: &str) -> Result<u32, String> {
    match value.trim().parse::<u32>() {
        Ok(width) if (16..=1920).contains(&width) => Ok(width),
        _ => Err(format!("max width {value:?} must be between 16 and 1920")),
    }
}

fn parse_args() -> Result<(api::Settings, bool), String> {
    let mut settings = api::Settings {
        url: std::env::var("USBKVM_URL").unwrap_or_else(|_| "https://usbkvm.local".into()),
        insecure: env_flag("USBKVM_INSECURE"),
        password: std::env::var("USBKVM_PASSWORD").ok().filter(|p| !p.is_empty()),
        max_width: match std::env::var("USBKVM_MAX_WIDTH") {
            Ok(value) => max_width(&value)?,
            Err(_) => 1280,
        },
    };
    let mut read_only = env_flag("USBKVM_READ_ONLY");
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--url" => settings.url = args.next().ok_or("--url needs a value")?,
            "--insecure" => settings.insecure = true,
            "--max-width" => settings.max_width = max_width(&args.next().ok_or("--max-width needs a value")?)?,
            "--read-only" => read_only = true,
            "-h" | "--help" => {
                println!("{USAGE}");
                std::process::exit(0);
            }
            other => return Err(format!("unknown argument {other:?}\n\n{USAGE}")),
        }
    }
    Ok((settings, read_only))
}

/// A JSON-RPC answer to request `id`.
fn reply(id: &Value, result: Result<Value, (i64, String)>) -> Value {
    match result {
        Ok(result) => json!({"jsonrpc": "2.0", "id": id, "result": result}),
        Err((code, text)) => json!({"jsonrpc": "2.0", "id": id, "error": {"code": code, "message": text}}),
    }
}

/// Writes one JSON-RPC message (one line) to stdout.
fn send(out: &Mutex<std::io::Stdout>, message: &Value) {
    let mut out = out.lock().unwrap_or_else(|e| e.into_inner());
    let _ = writeln!(out, "{message}");
    let _ = out.flush();
}

fn main() {
    let (settings, read_only) = match parse_args() {
        Ok(parsed) => parsed,
        Err(e) => {
            eprintln!("{e}");
            std::process::exit(2);
        }
    };
    let server = Arc::new(tools::Server::new(api::Client::new(settings), read_only));
    let out = Arc::new(Mutex::new(std::io::stdout()));

    for line in std::io::stdin().lock().lines() {
        let Ok(line) = line else { break };
        if line.trim().is_empty() {
            continue;
        }
        let message: Value = match serde_json::from_str(&line) {
            Ok(message) => message,
            Err(e) => {
                send(&out, &json!({"jsonrpc": "2.0", "id": null, "error": {"code": -32700, "message": format!("parse error: {e}")}}));
                continue;
            }
        };
        // Notifications (no id) need no answer: initialized, cancelled, ...
        let Some(id) = message.get("id").cloned() else { continue };
        let method = message.get("method").and_then(Value::as_str).unwrap_or_default().to_owned();
        let params = message.get("params").cloned().unwrap_or(Value::Null);
        match method.as_str() {
            "initialize" => {
                let asked = params.get("protocolVersion").and_then(Value::as_str).unwrap_or_default();
                let version = PROTOCOL_VERSIONS.iter().find(|v| **v == asked).unwrap_or(&PROTOCOL_VERSIONS[0]);
                send(
                    &out,
                    &reply(
                        &id,
                        Ok(json!({
                            "protocolVersion": version,
                            "capabilities": {"tools": {"listChanged": false}},
                            "serverInfo": {"name": "usbkvm", "version": env!("CARGO_PKG_VERSION")},
                            "instructions": server.instructions(),
                        })),
                    ),
                );
            }
            "ping" => send(&out, &reply(&id, Ok(json!({})))),
            "tools/list" => send(&out, &reply(&id, Ok(json!({"tools": server.list()})))),
            "tools/call" => {
                // Waits and action batches take seconds: other requests (pings) go on meanwhile.
                let (server, out) = (server.clone(), out.clone());
                std::thread::spawn(move || {
                    let name = params.get("name").and_then(Value::as_str).unwrap_or_default();
                    let arguments = params.get("arguments").cloned().unwrap_or_else(|| json!({}));
                    let result = server.call(name, &arguments);
                    send(&out, &reply(&id, result));
                });
            }
            _ => send(&out, &reply(&id, Err((-32601, format!("method not found: {method}"))))),
        }
    }
}
