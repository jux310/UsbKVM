//! Links libturbojpeg statically.
//!
//! libturbojpeg.a is looked up in TURBOJPEG_LIB_DIR, then in the usual places:
//! Debian's multiarch directory (libturbojpeg0-dev) and Homebrew's jpeg-turbo.

use std::env;
use std::path::{Path, PathBuf};

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-env-changed=TURBOJPEG_LIB_DIR");

    let os = env::var("CARGO_CFG_TARGET_OS").unwrap_or_default();
    let arch = env::var("CARGO_CFG_TARGET_ARCH").unwrap_or_default();

    let mut candidates: Vec<PathBuf> = Vec::new();
    if let Ok(dir) = env::var("TURBOJPEG_LIB_DIR") {
        candidates.push(dir.into());
    }
    if os == "linux" {
        candidates.push(format!("/usr/lib/{arch}-linux-gnu").into());
        candidates.push("/usr/lib".into());
        candidates.push("/usr/local/lib".into());
    } else if os == "macos" {
        candidates.push("/opt/homebrew/opt/jpeg-turbo/lib".into());
        candidates.push("/usr/local/opt/jpeg-turbo/lib".into());
    }

    let dir = candidates.iter().find(|dir| Path::new(dir).join("libturbojpeg.a").is_file()).unwrap_or_else(|| {
        panic!(
            "libturbojpeg.a not found in {candidates:?}: install libturbojpeg0-dev (Debian) \
                 or jpeg-turbo (Homebrew), or set TURBOJPEG_LIB_DIR"
        )
    });
    println!("cargo:rustc-link-search=native={}", dir.display());
    println!("cargo:rustc-link-lib=static=turbojpeg");
}
