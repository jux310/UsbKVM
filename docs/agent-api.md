# Agent API

UsbKVM has an HTTP API made for AI agents under `/api/agent/v1`. It gives scaled screenshots with a frame sequence number, a long poll that waits for the screen to change and settle, and batched keyboard and mouse input. The web UI uses the separate `/kvm/*` API.

|Endpoint|Description|
|-|-|
|`GET info`|Screen size, frame sequence number and the daemon `instance` it counts in (it restarts with the daemon), USB state, keyboard layout and LEDs, keys and buttons held, whether agents are paused, ms since the screen last changed, limits|
|`GET screenshot?format=jpeg\|png&max_width=&region=x,y,w,h&quality=`|Image of the screen. Headers: `X-Frame-Seq` (grows on every frame buffer update), `X-Scale` (screenshot pixels per screen pixel), `X-Screen-Size`, `X-Region`, `X-Image-Size`, `X-Instance`, `X-Last-Change-Ms`, `X-Display-Enabled` (`0`: the host is not using the display, so the image may be old)|
|`GET wait?since=<seq>&region=x,y,w,h&settle_ms=300&timeout_ms=5000`|Returns `{"seq", "changed", "timed_out", "changed_rects", "screen", "display_enabled"}` once the screen changed after `since` (default: now), optionally only inside `region`, and then stayed unchanged for `settle_ms`. `screen` is its `[width, height]` now. A `since` from before a daemon restart (ahead of the current frame number) gets `409`|
|`POST actions`|Runs a batch of actions in order and optionally returns a screenshot taken after the screen settled|

Example batch (`-k` accepts the device's self-signed certificate; with a password set, add `-u x:PASSWORD`). Coordinates are pixels of a screenshot taken with the given `scale` (and `origin`, the screen position of its top-left corner, for region screenshots):

```shell
curl -k https://usbkvm.local/api/agent/v1/actions -H 'Content-Type: application/json' -d '{
  "scale": 0.666667,
  "actions": [
    {"type": "click", "x": 640, "y": 360},
    {"type": "key", "keys": "ctrl+a"},
    {"type": "text", "text": "hello world\n"},
    {"type": "wait", "ms": 200}
  ],
  "screenshot_after": {"settle_ms": 300, "format": "jpeg", "max_width": 1280, "crop_to_changes": true}
}'
```

Action types: `key` (`keys` such as `"enter"`, `"ctrl+shift+esc"` or a raw HID usage like `"0x2c"`, plus `repeat` and `hold_ms`; single characters name the keys at those positions on a US keyboard), `text` (typed with the host's keyboard layout, dead keys included; `"\n"` is Enter; `delay_ms` before each key), `move`, `click` (`button`: left, right, middle), `double_click`, `right_click`, `drag` (`x`, `y`, `to_x`, `to_y`), `scroll` (`direction`: up or down, `amount` in wheel notches) and `wait` (`ms`). Pointer actions take `modifiers` (`"ctrl"`, `"ctrl+shift"`), held during the action. The whole batch is validated before anything is sent: an invalid action, a point or screenshot region outside the screen, or a character that the layout cannot type gives a `400` with the reason, the action index and the untypeable characters, and no input reaches the host. `"skip_untypeable": true` on a `text` action types the rest and lists what was skipped.

Request options:

- `screenshot_after`: `settle_ms`, `timeout_ms`, `format`, `max_width`, `quality`, `region` (what to capture), `watch_region` (where to wait for the change, default `region`), `require_change` (wait up to `timeout_ms` for a change; without it an unchanged screen counts as settled after `change_timeout_ms`, default 1000, because the host takes a few hundred milliseconds to paint the effect of an input), `crop_to_changes` (capture only the padded area that changed when it is under a third of the screen) and `omit_unchanged` (no image when nothing changed).
- `release_held`: release keys and buttons another client left held. Otherwise the batch gets `409` with `held` while the web UI holds any (its Ctrl, Alt and Meta toggles), so typed text does not turn into shortcuts. With `expect_unchanged` too, a release stops the batch (`409`): it may have changed the screen.
- `expect_unchanged`: `{"since": <seq>, "region": [x, y, w, h], "instance": "<instance>"}` refuses the batch (`409`, nothing sent) if the screen changed after the screenshot the actions were planned on, or if that screenshot came from another daemon instance.

The response is `{"executed", "seq_before", "seq", "changed_rects", "display_enabled"}` (`changed_rects`: up to 8 `[x, y, w, h]` rectangles in 32-pixel tiles covering what changed after the first action, or `null` when that is too long ago to know; `display_enabled`: `false` when the host is not using the display, for example turned off to save power, so an unchanged screen does not mean the input had no effect), plus `changed` and `timed_out` when `screenshot_after` is present, and `screenshot` (`format`, `width`, `height`, `scale`, `region`, `screen`, `instance`, `seq`, `changed`, `timed_out` and `data` in base64) unless `omit_unchanged` left the image out. Agent screenshots default to JPEG quality 80 at 4:4:4 (the `--jpeg-*` options set the web UI streams).

Limits: 256 KiB and 100 actions per batch, 2000 characters per `text`, 255 ms for `delay_ms`, 5 s for `hold_ms`, 50 for `repeat` and for the `amount` of a `scroll`, 10 s per `wait`, 60 s for all waits, key holds and typing delays of a batch together, 5 s for `settle_ms`, 30 s for `timeout_ms`. Batches run one at a time, in the order they came; each one is validated when its turn comes. Mouse actions use the absolute mouse and answer `409` if the relative mouse is the active pointer device; the API never switches it. While agents are paused from the web UI, batches get `423`, and a running batch stops between actions, between chunks of a long text or during a wait (releasing what it held; the `423` then says an action may have run in part). `release_held` taps Ctrl before releasing a held Alt or Win, so Windows does not open the menu bar or Start. Once a password is set from the web UI, the API needs it too (HTTP Basic, any user name; the MCP server reads it from `USBKVM_PASSWORD`); a `401` asks for it with a Basic challenge (the web UI's own requests, marked `UsbKVM-Web: 1`, get none and show its lock screen instead). A POST whose `Origin` header does not match `Host` gets `403`, which stops plain cross-site requests from other web pages, and a `Host` other than the Pi's IP addresses and own names gets `421`, which stops pages that point a DNS name of their own at the Pi (DNS rebinding). The delays of one `/kvm/keyboard` or `/kvm/pointer` batch add up to 60 s at most.

[crates/usbkvm-mcp](../crates/usbkvm-mcp) is an MCP server for this API that runs on the agent's machine, for example with Claude Code (`cargo install --path crates/usbkvm-mcp`).
