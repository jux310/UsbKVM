# usbkvm-mcp

MCP server (Rust, stdio) that lets an AI agent see and control the computer attached to a UsbKVM device, and manage the device's Wi-Fi networks. It runs on the agent's machine (not on the UsbKVM device), talks to the UsbKVM agent API (`/api/agent/v1`) and the web UI's Wi-Fi settings (`/kvm/wifi`) over HTTP(S), and uses the stdio transport.

## Tools

|Tool|What it does|
|-|-|
|`screenshot`|Capture the screen (JPEG or PNG), downscaled to `max_width`, optionally only a `region` in real screen pixels|
|`zoom`|A part of a screenshot at full resolution (PNG, up to about 960x600 screen pixels and 1280 on a side), to read small text|
|`wait_for_change`|Wait until the screen changes and then stays still; returns what changed|
|`act`|Run a batch of actions (keys, text, mouse, waits) in one call, then return what changed|
|`type_text`|Type text with the host's keyboard layout; reports the characters it cannot type instead of guessing|
|`key`|Press a key or chord such as `enter`, `ctrl+c`, `win+r`, `ctrl+shift+esc`|
|`click`|Click, double click or right/middle click at a point, optionally with `modifiers` such as `ctrl`|
|`move`|Move the pointer, to hover|
|`drag`|Press, move and release: select text, move or resize windows|
|`scroll`|Turn the mouse wheel up or down at a point|
|`info`|Screen size, frame sequence number, USB state, keyboard layout and LEDs, keys held, agent pause|
|`wifi_networks`|The Wi-Fi networks saved on the UsbKVM device, and the one it is connected through|
|`wifi_scan`|The Wi-Fi networks in range of the device: name, signal, password needed, saved|
|`wifi_add`|Save a Wi-Fi network (name and password) on the device; it joins it when it is in range and no other saved network is connected|
|`wifi_remove`|Remove a saved network by its `id`; removing the one in use cuts the device's link|

Each image comes with a `screenshot_id`. Mouse coordinates are pixels of an image: by default the most recent one this server had returned when the call was sent (a screenshot, a zoom or an input tool's crop), or the one named by `screenshot_id`. The server converts them to real screen pixels with that image's size and region, and refuses points outside it.

Input tools return what changed once the screen stopped changing (`screenshot="auto"`): a crop around the change when it is small (at full resolution up to `max_width`), the full screen when much changed, and no image when nothing changed, which saves most of the image tokens of a long session. `screenshot="full"` always returns the whole screen, `"none"` nothing.

`act` also takes `watch_region` (wait only for changes there, to ignore a clock or a blinking cursor elsewhere), `require_change`, `release_held` (release keys the web UI left held instead of refusing to run) and `expect_unchanged` (refuse to run if the screen changed around the action's points since the screenshot, so a click does not land on something that moved). The pointer tools take `release_held` too.

Input tools run one at a time, in the order the calls were sent. Cancelling a call (`notifications/cancelled`) stops its input on the computer and releases what it held, or drops it if it had not started.

## Install

From the repository (Rust):

```shell
cargo install --path crates/usbkvm-mcp
```

This puts the `usbkvm-mcp` command in `~/.cargo/bin`.

## Configuration

|Environment variable|Flag|Default|Meaning|
|-|-|-|-|
|`USBKVM_URL`|`--url`|`https://usbkvm.local`|Base URL of the UsbKVM device|
|`USBKVM_INSECURE`|`--insecure`|off|Set to `1` to skip TLS certificate checks, for a device served over HTTPS with its self-signed certificate|
|`USBKVM_PASSWORD`| |none|The password set in the web UI's Settings, if any (environment only, so it does not show in the process list)|
|`USBKVM_MAX_WIDTH`|`--max-width`|`1280`|Default screenshot width in pixels (16-1920)|
|`USBKVM_READ_ONLY`|`--read-only`|off|Set to `1` for only `screenshot`, `zoom`, `wait_for_change`, `info`, `wifi_networks` and `wifi_scan`: the agent can look but not type, click or change Wi-Fi|

## Claude Code

```shell
claude mcp add usbkvm \
  -e USBKVM_URL=https://usbkvm.local -e USBKVM_INSECURE=1 \
  -- usbkvm-mcp
```

Check it with `claude mcp list`, then ask Claude to take a screenshot of the remote computer.

For other MCP clients, use the same command and environment in their server configuration:

```json
{
  "mcpServers": {
    "usbkvm": {
      "command": "usbkvm-mcp",
      "env": {
        "USBKVM_URL": "https://usbkvm.local",
        "USBKVM_INSECURE": "1"
      }
    }
  }
}
```

## Notes

- Use an `https://` URL. A device with the default unit redirects `http://` to HTTPS, and the password is not sent again after that redirect, so a configuration from before HTTPS needs its URL updated (and `USBKVM_INSECURE=1` for the self-signed certificate).

- Without a password (set from the web UI's Settings) anyone who can reach the device can control the attached computer; with one, the MCP server needs it in `USBKVM_PASSWORD`.
- Text is typed with the host's keyboard layout, set on the device with `--keyboard-layout` (`info` shows it). Characters the layout cannot type (emoji, for example) are rejected. If Caps Lock is on, the keys it changes on that layout (also digits, symbols and AltGr letters on some) are sent with the opposite Shift state, so the text still comes out as written.
- Text goes to the window that has focus: click the field first, in the same `act` batch.
- Mouse actions need the absolute mouse, which is the default pointer mode. If the web UI switched to the relative mouse, the API answers with an error instead of switching the USB device back by itself.
- If an input call fails after it was sent (a dropped connection), the input may have reached the computer; the error says so. Take a screenshot before retrying. Failed screenshots and waits are retried once.
- A screen that never stops changing (a video, a blinking cursor inside the watched area) makes the settle wait run until `timeout_ms`; the result then has `timed_out: true` and the screenshot is still returned.
- While someone pauses agents from the web UI, input tools fail with HTTP 423.
- The Wi-Fi tools need the daemon's `--nmcli` (the packaged service has it) and a network path to the device: to move it to a new place, add the new network while it is still on the old one (otherwise join the device's setup network, `--setup-ap`, and add it from the web UI). The Raspberry Pi Zero 2 W only sees 2.4 GHz networks.
