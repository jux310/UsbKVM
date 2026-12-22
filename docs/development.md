# Development

## Build

With Docker (BuildKit; Docker Engine on x86-64 also needs [arm64 emulation](https://docs.docker.com/build/building/multi-platform/#install-qemu-manually), here and for the Linux tests below), for arm64 Linux:

```shell
cargo xtask build-pi
```

This builds the web UI, then the `usbkvm` binary with the release profile for the Cortex-A53, and writes `target/pi/usbkvm`. Dependencies stay compiled in Docker's build cache, so later builds only compile the workspace.

For development (Rust 1.89 or later and libturbojpeg: `brew install jpeg-turbo` on macOS, `libturbojpeg0-dev` on Debian; plus Chrome for the contrast check):

```shell
rustup target add wasm32-unknown-unknown
cargo install wasm-bindgen-cli --version 0.2.130 --locked   # the version of the wasm-bindgen crate in Cargo.lock
cargo xtask web                          # target/web (the web UI as WebAssembly), embedded at compile time
cargo test --workspace                   # daemon, API types and the web UI's logic (keys, layouts, input queues)
cargo fmt --all --check && cargo clippy --workspace --all-targets   # formatting and lints
cargo xtask contrast                     # contrast, layout, behavior and input in headless Chrome (CHROME=/path if needed)
cargo xtask contrast --screenshots DIR   # also save desktop, phone and settings PNGs
```

The USB gadget needs Linux, but `usbkvm --replay <recording> -l 127.0.0.1:8080` runs the whole server (decoder, encoders, HTTP, web UI and APIs) on any OS from a DisplayLink stream recorded on the device with `USBKVM_DL_RECORD=/path/file`. The Linux-only tests run in Docker, after `cargo xtask web` (the daemon embeds `target/web`):

```shell
docker run --rm --platform linux/arm64 -v "$PWD":/w -w /w -e CARGO_TARGET_DIR=/tmp/target rust:1-bookworm \
  sh -c 'apt-get update -qq && apt-get install -y -qq libturbojpeg0-dev && cargo test --workspace --locked'
```

The scripts that `cargo xtask deploy` runs on the Pi have tests of their own, which run them in containers with a fake daemon and systemctl:

```shell
cargo test -p xtask -- --ignored
```

CI runs all of this, with the web UI's lints for WebAssembly, `cargo check` on Rust 1.89 and `cargo audit` (also weekly), and builds the Pi's binary.

## Install and deploy

- Settings of your machine go in `.env` at the repository root (copy `.env.example`; Git ignores it), or in the environment, which takes precedence. `cargo xtask` reads it.
- New Raspberry Pi: write Raspberry Pi OS Lite 64-bit with cloud-init (Trixie or later) to the SD card, set `PI_USER`, `PI_PASSWORD`, `SSH_PUBKEY_FILE` and `WIFI_COUNTRY` (optionally `PI_HOSTNAME`, `PI_TIMEZONE` and `USBKVM_ARGS`), then `cargo xtask prepare-sd BOOTFS_DIR target/pi/usbkvm` sets up the user, SSH, the Wi-Fi country, the USB device mode, the unused parts off (Bluetooth, analog audio, camera and display probing, the 5 s at 1 GHz after every CPU burst) and the service for the first boot (and deletes those settings from the boot partition afterwards). No Wi-Fi network is saved: the Pi starts its setup access point (`UsbKVM`) and the web UI adds one.
- Any Debian-based system: see [systemd](../systemd), which also lists the stream options.
- Updates: `cargo xtask deploy [HOST]` (HOST defaults to `PI_HOSTNAME` with `.local`, the ssh user to `USBKVM_SSH_USER`, else `PI_USER`) builds `target/pi/usbkvm` from the checkout (as `cargo xtask build-pi`; `USBKVM_BIN=FILE` installs that file instead), copies it and the service units to the Pi, updates `config.txt` for the next boot and runs the new binary's self-test. It tries to restart in place first. If it needs to restart the service, it waits until at least five minutes after the last recorded USB re-plug or Pi boot (`FORCE=1` overrides that wait). `cargo xtask deploy --no-restart` stages the build for the next service start. `cargo xtask deploy --rollback` restores the saved binary, unit and web UI.
- Web UI: after a binary deploy the daemon serves the copy it embeds. For a web-only change, `cargo xtask deploy --web` builds the UI (with the wasm32 target and the wasm-bindgen CLI, see [Build](#build)) and publishes it in `/usr/share/usbkvm/www` (`--web-dir`), which comes first, without restarting the daemon or re-plugging USB. The running daemon must serve that directory and use the same API types (`cargo xtask api-hash`, shown by `usbkvm --version`), and any pending binary deploy must finish first. Open pages pick up the UI on reload.
- Extra daemon options for your host, such as its keyboard layout (`USBKVM_ARGS=--keyboard-layout kbdusx`), go to the Pi as the drop-in `/etc/systemd/system/usbkvm.service.d/local.conf`, which `prepare-sd` and every binary deploy write (and a deploy without `USBKVM_ARGS` removes; `--rollback` restores the one saved with that build).
- With a password set, set `USBKVM_PASSWORD` for the deploy checks (it goes to the Pi over ssh's input, not on a command line).

## Working on the Pi

A Pi in use stays plugged into its host, so a mistake reaches the host:

- Change the running service only with `cargo xtask deploy` (it keeps 5 minutes between USB re-plugs), and do not write to `/sys/kernel/config/usb_gadget`, `/sys/class/udc` or call `/kvm/usb/*` by hand. If the daemon stops reading USB, Windows' DisplayLink driver can freeze the host.
- Keep memory low: the daemon settles around 30-40 MB (about 60 MB at peak with several viewers), and the USB reads need 2 MB blocks of contiguous kernel memory (`vm.min_free_kbytes` keeps 32 MB free: `systemd/usbkvm-sysctl.conf`). Run heavy tests with `nice -n 19` under `flock /tmp/pi-bench.lock`, keep them short, and remember `/tmp` is RAM.
- Test a new build next to the live service with `usbkvm --replay <recording> -l 127.0.0.1:18080` (other ports): it never touches the USB gadget. Record a stream for it with `USBKVM_DL_RECORD=/var/tmp/name.bin` (and `USBKVM_DL_RECORD_SECONDS`). Recordings hold whatever the host showed, so they stay out of the repository; `DL_RECORDING=FILE` with `DL_RECORDING_SHA256` (its expected framebuffer hash prefix) runs the decoder test against one.
