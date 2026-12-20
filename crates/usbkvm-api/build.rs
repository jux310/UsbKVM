//! Sets `USBKVM_API_HASH` ([`SOURCE_HASH`](../src/lib.rs)): SHA-256 over each `*.rs` file of
//! `src` in name order (name, NUL, content, NUL), first 8 bytes in hex. The daemon shows it
//! in `usbkvm --version`, and `cargo xtask deploy --web` publishes a web UI only for a daemon
//! built against the same types.

use sha2::{Digest, Sha256};

fn main() {
    let dir = std::path::Path::new("src");
    println!("cargo:rerun-if-changed=src");
    let mut names: Vec<String> = std::fs::read_dir(dir)
        .expect("src")
        .filter_map(|e| e.ok())
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|n| n.ends_with(".rs"))
        .collect();
    names.sort();
    let mut hash = Sha256::new();
    for name in names {
        hash.update(name.as_bytes());
        hash.update([0]);
        hash.update(std::fs::read(dir.join(&name)).expect("source file"));
        hash.update([0]);
    }
    let hex: String = hash.finalize().iter().take(8).map(|b| format!("{b:02x}")).collect();
    println!("cargo:rustc-env=USBKVM_API_HASH={hex}");
}
