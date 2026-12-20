# UsbKVM

KVM over IP through a single USB port. The device presents itself to the host as a DisplayLink monitor plus a keyboard and mouse, so there is no HDMI input or capture card, and the host needs only the DisplayLink driver.

![A USB cable connects the host PC's front port to UsbKVM. A laptop on the same network displays the PC's desktop over Wi-Fi in a browser at usbkvm.local.](./docs/images/UsbKVM-illustration.png)

## Cabling

![JetKVM with external power uses Ethernet, HDMI and two USB cables. UsbKVM in the official Raspberry Pi Zero case uses one USB cable for video, input and power.](./docs/images/JetKVM-vs-UsbKVM.png)

<sub>Front and rear views from [JetKVM](https://jetkvm.com/docs/devices/jetkvm).</sub>

**JetKVM uses four cables** with [external power](https://jetkvm.com/blog/kickstarter-upgraded-hardware-faq). Ethernet connects it to the network, HDMI carries video, and the two USB cables carry input and power separately. If the host supplies power, you can skip the USB-C splitter and the second USB cable.

**UsbKVM uses one USB cable** for video, keyboard and mouse input, and power. The Raspberry Pi Zero 2 W connects to the network over Wi-Fi.

## Features

- Screen in the browser as H.264 from the Raspberry Pi hardware encoder over WebRTC, which works on the plain HTTP page; JPEG rectangles of the changed areas where H.264 cannot play
- Keyboard and mouse (absolute or relative), text and clipboard pasted as keystrokes
- Plug and play on Windows: when Windows extends its desktop onto UsbKVM, the device switches it to Duplicate by itself (once per PC, also from the lock screen), so it shows the main screen, and the mouse lands right also when Windows pads a desktop of another shape with black bars
- HTTP API and MCP server for AI agents
- Lock screen after a while without use (the video stops), optional password, and Wi-Fi setup from the web UI, with a setup access point when no saved network is in range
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

Build the Pi binary (needs Docker):

```shell
cargo xtask build-pi        # writes target/pi/usbkvm
```

Prepare a Raspberry Pi OS Lite 64-bit SD card (set `PI_USER`, `PI_PASSWORD` and `SSH_PUBKEY_FILE` first):

```shell
cargo xtask prepare-sd BOOTFS_DIR target/pi/usbkvm
```

Plug the Pi into the host. With no Wi-Fi network saved, it starts the open `UsbKVM` network a minute after boot. Join it from a phone or PC: the setup page usually opens by itself (otherwise open `http://10.42.0.1/`), lists the networks in range, and takes the password of the one you pick. The Pi tries it while `UsbKVM` stays on and shows the result; on success it turns `UsbKVM` off and is at `http://usbkvm.local/` on your network. It is plain HTTP, so no browser shows a certificate warning. Later updates go out with `cargo xtask deploy [HOST]`. For other Debian systems, see [systemd](./systemd).

## Limitations

- USB 2.0 bandwidth: fine for desktop work, frames drop on video and large moving areas
- Up to 1920x1080, in 16-bit color
- Needs the host's DisplayLink driver, so no BIOS or OS installer screens
- No file transfer; the clipboard goes only from the browser to the host

## Documentation

- [Web UI](./docs/web-ui.md)
- [Agent API](./docs/agent-api.md) and the [MCP server](./crates/usbkvm-mcp)
- [Development](./docs/development.md): building, testing, deploying and working on the Pi
- [Architecture](./ARCHITECTURE.md)
- [Measurements](./docs/results.md) and the [DisplayLink protocol](./docs/displaylink.md)
