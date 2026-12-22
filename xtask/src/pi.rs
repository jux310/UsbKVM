//! `cargo xtask build-pi`: builds the usbkvm daemon for the Raspberry Pi Zero 2 W (arm64,
//! glibc 2.36) in Docker, with the web UI embedded and libturbojpeg linked statically, and
//! writes `target/pi/usbkvm` (what `cargo xtask deploy` builds and installs). Needs Docker with
//! BuildKit; the build context is the repository without `target` and `.git`
//! (`.dockerignore`), and the recipe below goes to `docker build` on its standard input.
//! Compiled dependencies stay in BuildKit's cache between builds.

use std::io::Write;
use std::process::{Command, Stdio};

use crate::{Res, repo};

/// The Docker build: the web UI on the build machine's platform, then the arm64 binary.
///
/// Cargo recompiles what is newer than its last build, but COPY keeps the files' own times: a
/// file reverted to an older version would go unnoticed in the cached target directory. So
/// each build touches every source (and target/web) first, and only the dependencies are reused.
const RECIPE: &str = r#"# check=skip=FromPlatformFlagConstDisallowed
# The web UI (crates/webui, WebAssembly) does not depend on the target: build it on the
# host's platform with `cargo xtask web`.
# The wasm-bindgen CLI must be the crate's version (from Cargo.lock).
FROM --platform=$BUILDPLATFORM rust:1-bookworm AS web
RUN rustup target add wasm32-unknown-unknown
WORKDIR /src
COPY Cargo.lock ./
RUN cargo install wasm-bindgen-cli --locked --version "$(sed -n '/^name = "wasm-bindgen"$/{n;s/^version = "\(.*\)"$/\1/p;}' Cargo.lock)"
COPY Cargo.toml ./
COPY .cargo .cargo
COPY crates crates
COPY xtask xtask
RUN --mount=type=cache,id=usbkvm-web-target,target=/cache,sharing=locked \
    --mount=type=cache,id=usbkvm-web-registry,target=/usr/local/cargo/registry \
    find . -type f -exec touch {} + && CARGO_TARGET_DIR=/cache cargo xtask web

FROM --platform=linux/arm64 rust:1-bookworm AS build
RUN apt-get update \
    && apt-get install -y --no-install-recommends libturbojpeg0-dev \
    && rm -rf /var/lib/apt/lists/*
WORKDIR /src
COPY Cargo.toml Cargo.lock ./
COPY crates crates
COPY xtask xtask
COPY --from=web /src/target/web target/web
# The workspace release profile (fat LTO, one codegen unit, abort on panic), tuned
# for the Pi's cores, which lack the ARMv8 crypto extension that LLVM's cortex-a53 assumes
# (SIGILL in AES and SHA code otherwise). The check at the end: no libturbojpeg.so (or any
# other library beyond glibc and libgcc) at run time.
ENV RUSTFLAGS="-C target-cpu=cortex-a53 -C target-feature=-aes,-sha2"
RUN --mount=type=cache,id=usbkvm-target,target=/cache,sharing=locked \
    --mount=type=cache,id=usbkvm-registry,target=/usr/local/cargo/registry \
    find . -type f -exec touch {} + \
    && CARGO_TARGET_DIR=/cache cargo build --release --locked -p usbkvm \
    && mkdir -p /out \
    && cp /cache/release/usbkvm /out/usbkvm \
    && strip /out/usbkvm \
    && ! ldd /out/usbkvm | grep -v -E 'linux-vdso|libc\.so|libm\.so|libgcc_s|ld-linux|libpthread|libdl|librt'

FROM scratch
COPY --from=build /out/usbkvm /usbkvm
"#;

pub fn run(args: &[String]) -> Res<()> {
    if !args.is_empty() {
        return Err("usage: cargo xtask build-pi".into());
    }
    let root = repo();
    let mut docker = Command::new("docker")
        .args(["build", "--platform", "linux/arm64", "-f", "-", "-o"])
        .arg(root.join("target/pi"))
        .arg(&root)
        .stdin(Stdio::piped())
        .spawn()
        .map_err(|e| format!("docker: {e}"))?;
    docker.stdin.take().expect("stdin").write_all(RECIPE.as_bytes()).map_err(|e| format!("docker: {e}"))?;
    if !docker.wait().map_err(|e| format!("docker: {e}"))?.success() {
        return Err("docker build failed".into());
    }
    println!("{}", root.join("target/pi/usbkvm").display());
    Ok(())
}
