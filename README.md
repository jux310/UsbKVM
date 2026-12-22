# UsbKVM

KVM over IP through a single USB port. The device presents itself to the host as a DisplayLink monitor plus a keyboard and mouse, so there is no HDMI input or capture card, and the host needs only the DisplayLink driver.

![A USB cable connects the host PC's front port to UsbKVM. A laptop on the same network displays the PC's desktop over Wi-Fi in a browser at usbkvm.local.](./docs/images/UsbKVM-illustration.png)

## Cabling

![JetKVM with external power uses Ethernet, HDMI and two USB cables. UsbKVM in the official Raspberry Pi Zero case uses one USB cable for video, input and power.](./docs/images/JetKVM-vs-UsbKVM.png)

<sub>Front and rear views from [JetKVM](https://jetkvm.com/docs/devices/jetkvm).</sub>

**JetKVM uses four cables** with [external power](https://jetkvm.com/blog/kickstarter-upgraded-hardware-faq). Ethernet connects it to the network, HDMI carries video, and the two USB cables carry input and power separately. If the host supplies power, you can skip the USB-C splitter and the second USB cable.

**UsbKVM uses one USB cable** for video, keyboard and mouse input, and power. The Raspberry Pi Zero 2 W connects to the network over Wi-Fi.

## Features

- Screen in the browser as H.264 from the Raspberry Pi hardware encoder over WebRTC; JPEG rectangles of the changed areas where H.264 cannot play
- Keyboard and mouse (absolute or relative), text and clipboard pasted as keystrokes
- Plug and play on Windows: when Windows extends its desktop onto UsbKVM, the device switches it to Duplicate by itself (once per PC, also from the lock screen), so it shows the main screen, and the mouse lands right also when Windows pads a desktop of another shape with black bars
- HTTP API and MCP server for AI agents
- HTTPS with a self-signed certificate, lock screen after a while without use (the video stops), optional password, and Wi-Fi setup from the web UI, with a setup access point when no saved network is in range
- Written in Rust: one binary with no runtime dependencies beyond glibc, web UI compiled to WebAssembly

## Host support

|OS|Driver|
|-|-|
|Windows 10+|Installed automatically by Windows Update|
|Linux|Mainline `udl` driver (or the proprietary DisplayLink driver)|
|macOS|DisplayLink Manager app|
|Android|DisplayLink Presenter app|

## Requirements

- A board with a USB device (OTG) port and an ARM64 CPU; built for the Raspberry Pi Zero 2 W
- Linux with ConfigFS, FunctionFS and the HID gadget; glibc 2.36+ (Debian 12, Raspberry Pi OS)
- About 40 MB of RAM (60 MB at peak)

## Quick start

On the computer you build from (macOS or Linux) you need [Rust](https://rustup.rs/) 1.89 or later, Docker (BuildKit, running; Docker Engine on x86-64 also needs [arm64 emulation](https://docs.docker.com/build/building/multi-platform/#install-qemu-manually)) and OpenSSL (on macOS from Homebrew: the system's cannot make the login password's hash), plus an SSH key for the Pi. For the Pi: a Raspberry Pi Zero 2 W, a microSD card with Raspberry Pi OS Lite 64-bit (Trixie or later) and a USB data cable to the host.

Build the Pi binary in Docker:

```shell
cargo xtask build-pi        # writes target/pi/usbkvm
```

Prepare the SD card: `BOOTFS_DIR` is where its boot partition is mounted (`/Volumes/bootfs` on macOS). Copy `.env.example` to `.env` and fill it in first (`PI_USER`, `PI_PASSWORD`, `SSH_PUBKEY_FILE`, `WIFI_COUNTRY`, and optionally the host's keyboard layout); `.env` stays out of Git:

```shell
cargo xtask prepare-sd BOOTFS_DIR target/pi/usbkvm
```

Plug the Pi into the host. With no Wi-Fi network saved, it starts the open `UsbKVM` network a minute after boot. Join it from a phone or PC: the setup page usually opens by itself (otherwise open `http://10.42.0.1/`), lists the networks in range, and takes the password of the one you pick. The Pi tries it while `UsbKVM` stays on and shows the result; on success it turns `UsbKVM` off and is at `https://usbkvm.local/` on your network. The certificate is self-signed, made by the device on its first start, so each browser warns once before it opens the page. Set a password in Settings right away (see [Security](#security)). Later updates go out with `cargo xtask deploy [HOST]`. For other Debian systems, see [systemd](./systemd).

## Limitations

- USB 2.0 bandwidth: fine for desktop work, frames drop on video and large moving areas
- Up to 1920x1080, in 16-bit color
- Needs the host's DisplayLink driver, so no BIOS or OS installer screens
- No file transfer; the clipboard goes only from the browser to the host

## Security

UsbKVM types and clicks on the host, so whoever reaches its web UI controls that computer.

- The password is optional and there is none at first: until one is set in Settings, anyone on the network can use the KVM, and can also set a password of their own. Set one as soon as the device is on your network.
- The setup network `UsbKVM` is open. It only offers the Wi-Fi setup, and once a password is set it asks for it, but without one anyone in range of an unconnected device can move it to a network of theirs.
- The web UI and the APIs use HTTPS with a self-signed certificate. Browsers warn because nobody vouches for it, but the traffic is encrypted. Plain HTTP redirects to HTTPS, except on the setup network.

Report vulnerabilities as described in [SECURITY.md](./SECURITY.md).

## Documentation

- [Web UI](./docs/web-ui.md)
- [Agent API](./docs/agent-api.md) and the [MCP server](./crates/usbkvm-mcp)
- [Development](./docs/development.md): building, testing, deploying and working on the Pi
- [Architecture](./ARCHITECTURE.md)
- [Measurements](./docs/results.md) and the [DisplayLink protocol](./docs/displaylink.md)

## License

UsbKVM is free software under the [GNU General Public License, version 3](./LICENSE) or (at your option) any later version.

The keyboard layouts in `crates/webui/static/kvm/kbd` are converted from the data of [kbdlayout.info](https://kbdlayout.info/).

UsbKVM is not affiliated with or endorsed by DisplayLink or Synaptics. DisplayLink is a trademark of its owner, used here only to name the protocol and the drivers UsbKVM works with. To be driven by the standard DisplayLink drivers, the device identifies itself with DisplayLink's USB vendor and product IDs (`17e9:4010`).
