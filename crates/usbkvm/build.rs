//! Embeds the web UI built into `target/web` (`cargo xtask web`) as a list of (path, bytes,
//! modification time) in `$OUT_DIR/assets.rs`.

use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

fn walk(root: &Path, dir: &Path, out: &mut Vec<(String, PathBuf, u64)>) {
    let mut entries: Vec<_> = std::fs::read_dir(dir).unwrap().filter_map(|e| e.ok()).collect();
    entries.sort_by_key(|e| e.file_name());
    for entry in entries {
        let name = entry.file_name().to_string_lossy().into_owned();
        if name.starts_with('.') {
            continue;
        }
        let path = entry.path();
        println!("cargo:rerun-if-changed={}", path.display());
        let meta = std::fs::metadata(&path).unwrap();
        if meta.is_dir() {
            walk(root, &path, out);
        } else if meta.is_file() {
            let rel = path.strip_prefix(root).unwrap().components().map(|c| c.as_os_str().to_string_lossy().into_owned()).collect::<Vec<_>>().join("/");
            let mtime = meta.modified().ok().and_then(|t| t.duration_since(UNIX_EPOCH).ok()).map_or(0, |d| d.as_secs());
            out.push((rel, path, mtime));
        }
    }
}

fn main() {
    let manifest = PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").unwrap());
    let repo = manifest.join("../..").canonicalize().unwrap();
    let dist = repo.join("target/web");
    println!("cargo:rerun-if-changed={}", dist.display());
    let viewer = dist.join("kvm/viewer.html");
    if !viewer.is_file() {
        panic!("{} not found: build the web UI first (cargo xtask web)", viewer.display());
    }
    let root = dist;
    let mut files = Vec::new();
    walk(&root, &root, &mut files);

    let mut code = String::new();
    code.push_str(&format!("/// Where the embedded assets come from.\npub static EMBEDDED_ROOT: &str = {:?};\n", root.display().to_string()));
    code.push_str("/// (path, content, modification time in seconds since the Unix epoch)\npub static EMBEDDED: &[(&str, &[u8], u64)] = &[\n");
    for (rel, path, mtime) in files {
        code.push_str(&format!("    ({:?}, include_bytes!({:?}), {}),\n", rel, path.display().to_string(), mtime));
    }
    code.push_str("];\n");
    let out = PathBuf::from(std::env::var("OUT_DIR").unwrap()).join("assets.rs");
    std::fs::write(out, code).unwrap();
}
