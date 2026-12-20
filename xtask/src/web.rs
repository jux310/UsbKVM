//! `cargo xtask web`: builds target/web, the web UI (crates/webui) compiled to WebAssembly
//! and bound with wasm-bindgen (kvm/viewer.js, kvm/viewer_bg.wasm), next to a copy of
//! crates/webui/static, each compressible file also as .gz. The daemon embeds target/web at
//! compile time.
//!
//! Needs the wasm32-unknown-unknown target (`rustup target add wasm32-unknown-unknown`) and
//! the wasm-bindgen CLI of the same version as the crate in Cargo.lock
//! (`cargo install wasm-bindgen-cli --version <version> --locked`).

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Command;

use crate::{Res, repo};

/// Copies `from` into `to`, recursively.
fn copy_dir(from: &Path, to: &Path) -> Res<()> {
    std::fs::create_dir_all(to).map_err(|e| format!("{}: {e}", to.display()))?;
    for entry in std::fs::read_dir(from).map_err(|e| format!("{}: {e}", from.display()))? {
        let entry = entry.map_err(|e| e.to_string())?;
        let target = to.join(entry.file_name());
        if entry.file_type().map_err(|e| e.to_string())?.is_dir() {
            copy_dir(&entry.path(), &target)?;
        } else {
            std::fs::copy(entry.path(), &target).map_err(|e| format!("{}: {e}", target.display()))?;
        }
    }
    Ok(())
}

/// A `.gz` copy (level 9) next to each compressible file under `dir`.
fn gzip_copies(dir: &Path) -> Res<()> {
    for entry in std::fs::read_dir(dir).map_err(|e| format!("{}: {e}", dir.display()))? {
        let path = entry.map_err(|e| e.to_string())?.path();
        if path.is_dir() {
            gzip_copies(&path)?;
            continue;
        }
        let compressible = path.extension().and_then(|e| e.to_str()).is_some_and(|e| matches!(e, "html" | "js" | "wasm" | "json" | "svg"));
        if compressible {
            let content = std::fs::read(&path).map_err(|e| format!("{}: {e}", path.display()))?;
            let mut encoder = flate2::GzBuilder::new().write(Vec::new(), flate2::Compression::best());
            encoder.write_all(&content).map_err(|e| e.to_string())?;
            let gz = encoder.finish().map_err(|e| e.to_string())?;
            let mut name = path.clone().into_os_string();
            name.push(".gz");
            std::fs::write(&name, gz).map_err(|e| format!("{}: {e}", path.display()))?;
        }
    }
    Ok(())
}

/// The version of `name` in Cargo.lock.
fn locked_version(lock: &str, name: &str) -> Option<String> {
    let mut lines = lock.lines();
    while let Some(line) = lines.next() {
        if line == format!("name = \"{name}\"") {
            return lines.next()?.strip_prefix("version = \"")?.strip_suffix('"').map(str::to_owned);
        }
    }
    None
}

fn run(command: &mut Command, what: &str) -> Res<()> {
    let status = command.status().map_err(|e| format!("{what}: {e}"))?;
    if status.success() { Ok(()) } else { Err(format!("{what} failed")) }
}

/// Builds the web UI into `dist` (default target/web) with the Cargo `features` of
/// crates/webui (`contrast-probe` for `cargo xtask contrast`).
pub fn build(features: &str, dist: Option<PathBuf>) -> Res<()> {
    let root = repo();
    let dist = dist.unwrap_or_else(|| root.join("target/web"));
    let target = std::env::var_os("CARGO_TARGET_DIR").map(PathBuf::from).unwrap_or_else(|| root.join("target"));

    let lock = std::fs::read_to_string(root.join("Cargo.lock")).map_err(|e| format!("Cargo.lock: {e}"))?;
    let want = locked_version(&lock, "wasm-bindgen").ok_or("Cargo.lock has no wasm-bindgen")?;
    let have = Command::new("wasm-bindgen")
        .arg("--version")
        .output()
        .ok()
        .map(|o| String::from_utf8_lossy(&o.stdout).split_whitespace().nth(1).unwrap_or_default().to_owned());
    if have.as_deref() != Some(want.as_str()) {
        return Err(format!(
            "wasm-bindgen {}, the crate is {want}: cargo install wasm-bindgen-cli --version {want} --locked",
            have.as_deref().unwrap_or("not found")
        ));
    }

    let cargo = std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into());
    let mut build = Command::new(cargo);
    build.arg("build").arg("--manifest-path").arg(root.join("Cargo.toml"));
    build.args(["--locked", "--profile", "wasm", "-p", "webui", "--target", "wasm32-unknown-unknown"]);
    if !features.is_empty() {
        build.args(["--features", features]);
    }
    run(&mut build, "cargo build of the web UI")?;

    if dist.exists() {
        std::fs::remove_dir_all(&dist).map_err(|e| format!("{}: {e}", dist.display()))?;
    }
    copy_dir(&root.join("crates/webui/static"), &dist)?;
    run(
        Command::new("wasm-bindgen")
            .args(["--target", "web", "--no-typescript", "--remove-name-section", "--remove-producers-section", "--out-dir"])
            .arg(dist.join("kvm"))
            .args(["--out-name", "viewer"])
            .arg(target.join("wasm32-unknown-unknown/wasm/webui.wasm")),
        "wasm-bindgen",
    )?;
    // A gzip copy of each compressible file, which the daemon serves to browsers that take it.
    gzip_copies(&dist)
}

#[cfg(test)]
mod tests {
    #[test]
    fn finds_locked_versions() {
        let lock = "[[package]]\nname = \"wasm-bindgen\"\nversion = \"0.2.130\"\n";
        assert_eq!(super::locked_version(lock, "wasm-bindgen").as_deref(), Some("0.2.130"));
        assert_eq!(super::locked_version(lock, "serde"), None);
    }
}
