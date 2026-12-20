//! Repository tasks, run as `cargo xtask <task>` (the alias is in `.cargo/config.toml`).

mod contrast;
mod deploy;
mod kbd;
mod pi;
mod sd;
mod web;

use std::path::{Path, PathBuf};

pub type Res<T> = Result<T, String>;

const HELP: &str = "cargo xtask <task>

  web [--features F] [--dist DIR]   build target/web: the web UI as WebAssembly, its page and
                                    layouts, and a .gz copy of each compressible file
  contrast [--dist DIR] [--screenshots DIR]
                                    check the viewer in headless Chrome and optionally save PNGs
  api-hash                          the hash of the API types that `usbkvm --version` shows
  build-pi                          build target/pi/usbkvm, the arm64 daemon for the Pi (Docker)
  deploy [--rollback] [--no-restart] [--web] [HOST]
                                    build-pi, then install it (or only the web UI) on the Pi
  prepare-sd BOOTFS_DIR USBKVM_BINARY
                                    set up a Raspberry Pi OS boot partition for the first boot
  kbd-download OUTPUT_DIR < klids.txt
                                    download layouts from kbdlayout.info (KLID<TAB>notes lines)
  kbd-convert [-s] [-o] [-p] FILE.xml...
                                    convert them into crates/webui/static/kvm/kbd/*.json (-s: HID usages)";

/// The repository root.
pub fn repo() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("..").canonicalize().expect("repository root")
}

fn run(args: &[String]) -> Res<()> {
    let rest = args.get(1..).unwrap_or_default();
    match args.first().map(String::as_str) {
        Some("web") => {
            let (mut features, mut dist) = (String::new(), None);
            let mut it = rest.iter();
            while let Some(arg) = it.next() {
                match arg.as_str() {
                    "--features" => features = it.next().ok_or("--features needs a value")?.clone(),
                    "--dist" => dist = Some(PathBuf::from(it.next().ok_or("--dist needs a value")?)),
                    other => return Err(format!("unknown option {other}\n\n{HELP}")),
                }
            }
            web::build(&features, dist)
        }
        Some("contrast") => contrast::run(rest),
        Some("api-hash") => {
            println!("{}", usbkvm_api::SOURCE_HASH);
            Ok(())
        }
        Some("build-pi") => pi::run(rest),
        Some("deploy") => deploy::run(rest),
        Some("prepare-sd") => sd::run(rest),
        Some("kbd-download") => kbd::download(rest),
        Some("kbd-convert") => kbd::convert_files(rest),
        Some("help" | "-h" | "--help") | None => {
            println!("{HELP}");
            Ok(())
        }
        Some(other) => Err(format!("unknown task {other}\n\n{HELP}")),
    }
}

/// `KEY=VALUE` lines of the git-ignored `.env` at the repository root (see `.env.example`):
/// this machine's settings for the tasks. A variable already set in the environment wins.
fn load_env_file() -> Res<()> {
    let path = repo().join(".env");
    let text = match std::fs::read_to_string(&path) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(format!("{}: {e}", path.display())),
    };
    for (n, line) in text.lines().enumerate() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let (key, value) = line.split_once('=').ok_or_else(|| format!("{}:{}: expected KEY=VALUE", path.display(), n + 1))?;
        let key = key.trim();
        if key.is_empty() || key.contains(['\0', ' ']) || value.contains('\0') {
            return Err(format!("{}:{}: invalid KEY=VALUE line", path.display(), n + 1));
        }
        if std::env::var_os(key).is_none() {
            // SAFETY: called first in main, before any other thread starts.
            unsafe { std::env::set_var(key, value.trim()) };
        }
    }
    Ok(())
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if let Err(e) = load_env_file() {
        eprintln!("{e}");
        std::process::exit(1);
    }
    if let Err(e) = run(&args) {
        eprintln!("{e}");
        std::process::exit(1);
    }
}
