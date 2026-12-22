//! MCP server for UsbKVM: runs on the agent's machine and talks to the UsbKVM agent API
//! (`/api/agent/v1`) over HTTP(S). Transport: stdio (newline-delimited JSON-RPC 2.0).

mod api;
#[cfg(test)]
mod fake;
mod rpc;
mod tools;

const USAGE: &str = "usage: usbkvm-mcp [--url URL] [--insecure] [--max-width 16-1920] [--read-only]

MCP server (stdio) for a UsbKVM device.
  --url URL         UsbKVM base URL (env USBKVM_URL, default https://usbkvm.local)
  --insecure        accept a self-signed TLS certificate (env USBKVM_INSECURE=1)
  --max-width N     default screenshot width, 16-1920 (env USBKVM_MAX_WIDTH, default 1280)
  --read-only       only the tools that look: screenshot, zoom, wait, info and
                    listing Wi-Fi networks (env USBKVM_READ_ONLY=1)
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

fn main() {
    let (settings, read_only) = match parse_args() {
        Ok(parsed) => parsed,
        Err(e) => {
            eprintln!("{e}");
            std::process::exit(2);
        }
    };
    let server = tools::Server::new(api::Client::new(settings), read_only);
    rpc::serve(std::io::stdin().lock(), std::io::stdout(), server);
}
