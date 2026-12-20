//! Static web assets: the web UI (WebAssembly, `crates/webui`), embedded at compile time from `target/web`;
//! `--web-dir` serves files from a directory first.

use std::collections::HashMap;
use std::path::{Component, Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use bytes::Bytes;

mod embedded {
    include!(concat!(env!("OUT_DIR"), "/assets.rs"));
}

pub use embedded::EMBEDDED_ROOT;

#[derive(Clone, Debug)]
pub struct Asset {
    pub media_type: &'static str,
    pub modified: SystemTime,
    pub content: Bytes,
}

/// Media type by extension: html, css, js, json, svg and wasm, plus a few other web types.
pub fn media_type(name: &str) -> &'static str {
    let ext = Path::new(name).extension().and_then(|e| e.to_str()).unwrap_or("").to_ascii_lowercase();
    match ext.as_str() {
        "html" | "htm" => "text/html",
        "css" => "text/css",
        "js" | "mjs" => "application/javascript",
        "json" | "map" => "application/json",
        "svg" => "image/svg+xml",
        "png" => "image/png",
        "ico" => "image/x-icon",
        "woff2" => "font/woff2",
        "txt" => "text/plain",
        "wasm" => "application/wasm",
        _ => "application/octet-stream",
    }
}

/// The embedded assets, looked up case-insensitively without leading or trailing slashes.
pub struct Assets {
    map: HashMap<String, Asset>,
}

impl Assets {
    pub fn embedded() -> Self {
        let map = embedded::EMBEDDED
            .iter()
            .map(|(path, content, mtime)| {
                (
                    path.to_lowercase(),
                    Asset { media_type: media_type(path), modified: UNIX_EPOCH + Duration::from_secs(*mtime), content: Bytes::from_static(content) },
                )
            })
            .collect();
        Self { map }
    }

    pub fn get(&self, path: &str) -> Option<&Asset> {
        self.map.get(&path.trim_matches('/').to_lowercase())
    }

    pub fn len(&self) -> usize {
        self.map.len()
    }

    pub fn is_empty(&self) -> bool {
        self.map.is_empty()
    }
}

/// The file under `root` for a request path, when it exists and does not
/// escape `root`.
pub fn file_asset(root: &Path, path: &str) -> Option<PathBuf> {
    let mut full = root.to_path_buf();
    for component in Path::new(path.trim_matches('/')).components() {
        match component {
            Component::Normal(c) => full.push(c),
            Component::ParentDir => {
                if !full.pop() {
                    return None;
                }
            }
            Component::CurDir => {}
            Component::RootDir | Component::Prefix(_) => return None,
        }
    }
    if !full.starts_with(root) {
        return None;
    }
    std::fs::metadata(&full).ok().filter(|m| m.is_file()).map(|_| full)
}

pub async fn read_file_asset(path: &Path) -> std::io::Result<Asset> {
    let content = tokio::fs::read(path).await?;
    let modified = tokio::fs::metadata(path).await?.modified().unwrap_or(UNIX_EPOCH);
    Ok(Asset { media_type: media_type(&path.to_string_lossy()), modified, content: Bytes::from(content) })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn embeds_the_viewer() {
        let assets = Assets::embedded();
        let viewer = assets.get("/kvm/viewer.html").expect("viewer.html embedded");
        assert_eq!(viewer.media_type, "text/html");
        assert!(assets.get("KVM/Viewer.HTML").is_some());
        assert!(assets.get("kvm/viewer.js").is_some());
        assert_eq!(assets.get("kvm/viewer_bg.wasm").expect("viewer_bg.wasm embedded").media_type, "application/wasm");
        assert!(EMBEDDED_ROOT.ends_with("target/web"));
        assert!(assets.get("kvm/nope.js").is_none());
    }

    #[test]
    fn file_assets_stay_inside_root() {
        let dir = std::env::temp_dir().join(format!("usbkvm-www-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("kvm")).unwrap();
        std::fs::write(dir.join("kvm/a.js"), "x").unwrap();
        assert!(file_asset(&dir, "/kvm/a.js").is_some());
        assert!(file_asset(&dir, "kvm/../kvm/a.js").is_some());
        assert!(file_asset(&dir, "kvm").is_none());
        assert!(file_asset(&dir, "../etc/passwd").is_none());
        assert!(file_asset(&dir, "kvm/../../x").is_none());
        std::fs::remove_dir_all(dir).unwrap();
    }
}
