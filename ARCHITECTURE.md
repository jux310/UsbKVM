# UsbKVM architecture

UsbKVM is a Rust daemon (`usbkvm`) and a web UI written in Rust and compiled to
WebAssembly (`webui`). Both build against the same API types (`usbkvm-api`).

Rules for working on the Pi are in [docs/development.md](./docs/development.md#working-on-the-pi).

## Layout

Cargo workspace at the repository root (`Cargo.toml`): the crates in `crates/`, the
repository tasks in `xtask/`, edition 2024 and Rust 1.89 or later for all of them (version,
edition and the internal crates are declared once in the workspace). Code is formatted with
`cargo fmt --all` (`rustfmt.toml`) and kept free of `cargo clippy` warnings, on macOS, for
`wasm32-unknown-unknown` (the web UI) and on arm64 Linux (the gadget and V4L2 code). Build
outputs stay in `target/`: `target/web` (the web UI the daemon embeds), `target/pi` (the
arm64 binary from `cargo xtask build-pi`) and `target/contrast`.

| Crate | Path | Contents |
|-|-|-|
| `usbkvm-api` | `crates/usbkvm-api` | The request and response bodies of `/kvm/*` and `/api/agent/v1/*` (serde), the JSON writer of the responses, and the Caps Lock rule of the keyboard layouts (which keys each Windows layout applies it to); used by the daemon and the web UI. |
| `dldecode` | `crates/dldecode` | Comp16/Comp8 nibble decoder (NEON stores) and the parallel transfer decoder `par`: workers decode whole transfers ahead, one commit thread applies them in order. |
| `displaylink` | `crates/displaylink` | The DisplayLink device model: registers, 16 MiB framebuffer with slack, every command, decompression tables, frame syncs, dirty map, extracting the RGB565 frame, EDID builder, vendor descriptor, answers to vendor control requests, sequential and parallel decoder drivers. Pure logic, no I/O, builds and tests on macOS. |
| `usbg` | `crates/usbg` | ConfigFS gadget (device, strings, config, FunctionFS and HID functions), UDC bind/unbind and state, FunctionFS ep0 (descriptors, strings, event loop, control requests through a callback trait), bulk OUT reads with Linux AIO keeping N reads queued at all times, HID report writers and the keyboard LED reader. Linux only (cfg), with the pure parts testable anywhere. |
| `video` | `crates/video` | Frame publisher (sync-aware, on demand, partial diffs from the dirty map), published RGB565 frame with update sequence and dirty tiles, JPEG (libturbojpeg, static) incl. RGB565 to YUV, V4L2 M2M H.264 encoder (`src/v4l2.rs`), rect stream hub (encode once per setting, fan out) and H.264 hub. |
| `usbkvm` | `crates/usbkvm` | The binary: CLI, startup order, HTTP(S) server (axum on hyper, rustls, self-signed P-256 certificate with host-name SANs via rcgen), the `/kvm/*` endpoints, the WebRTC sessions of the H.264 stream (`src/webrtc.rs`: str0m with its cryptography from dimpl, ring and `aes`), the agent API `/api/agent/v1/*`, the events long-poll, embedded web assets, statistics line, recording and replay modes, SIGUSR1 debug toggle, fail-fast rules. |
| `usbkvm-mcp` | `crates/usbkvm-mcp` | MCP server (stdio JSON-RPC, no SDK) for the agent API, run on the agent's machine: screenshots as coordinate frames, zoom, waits and input tools, plus the device's saved Wi-Fi networks through `/kvm/wifi` (ureq with rustls). |
| `xtask` | `xtask` | Repository tasks, `cargo xtask <task>` (alias in `.cargo/config.toml`): `web` (build `target/web`), `contrast` (the web UI with its `contrast-probe` feature, `window.usbkvmContrast()` in `crates/webui/src/probe.rs`, served with a mock `/kvm/*` API and checked for contrast and layout in both themes, for what it does when streams end, tabs hide or requests fail, and for the requests that keys, mouse and touches send, in headless Chrome over the DevTools pipe), `api-hash`, `deploy` (to the Pi over ssh: a restart in place, or one restart with the 5-minute re-plug rule; the steps on the Pi are `sh` scripts it sends over ssh's stdin), `prepare-sd`, `kbd-download` and `kbd-convert`. |
| `webui` | `crates/webui` | The web UI, compiled to `wasm32-unknown-unknown` and bound with wasm-bindgen and web-sys (no framework, the DOM of `crates/webui/static/kvm/viewer.html`): the screen streams (H.264 over WebRTC drawn into the screen canvas, JPEG rects), keyboard and mouse input, session status, toolbar tools, the settings drawer, USB, agent, Wi-Fi and password state, the lock screen (also after a while without input, which stops the stream), and the setup page served instead of the viewer on the Pi's setup network. The logic without a browser (key codes, layouts, the input request queues, what a phone keyboard changed, mouse positions and the wheel, when to fall back to JPEG) is tested natively. |

Web UI: `cargo xtask web` builds `crates/webui` (Cargo profile `wasm`, optimized for size)
and runs wasm-bindgen into `target/web/kvm` (`viewer.js`, `viewer_bg.wasm`) next to a copy
of `crates/webui/static` (the page with its styles inline, icons, layouts) and a `.gz` copy of each
compressible file; `viewer.html` imports `viewer.js` and calls its `init`. The `usbkvm` crate embeds `target/web` at compile time.
`cargo xtask kbd-download` downloads keyboard layouts from kbdlayout.info and
`cargo xtask kbd-convert` converts them into `crates/webui/static/kvm/kbd/*.json` with the HID
usages of `crates/webui/src/keys.rs`; ten ship (`KEYBOARD_LAYOUTS` there), about 90% of
computer users.

## usbg

Public API (`crates/usbg`). Pure modules build and test on any OS; `ffs`,
`aio` and the mount helpers are `cfg(target_os = "linux")`.

```rust
// desc: FunctionFS wire formats
pub struct Descriptor;                    // raw, 2..=255 bytes, bLength checked
impl Descriptor { pub fn from_bytes(&[u8]) -> Result<Self, InvalidDescriptor>; pub fn bytes(&self) -> &[u8]; }
pub struct InterfaceDescriptor { interface_number, alternate_setting, num_endpoints,
    interface_class, interface_subclass, interface_protocol, interface_string_index } // Into<Descriptor>
pub struct EndpointDescriptor { endpoint_address, attributes, max_packet_size, interval } // 7 bytes
pub mod flags { HAS_FS_DESC, HAS_HS_DESC, HAS_SS_DESC, ..., ALL_CTRL_RECIP, CONFIG0_SETUP }
pub fn descriptors_blob(fs: &[Descriptor], hs: &[Descriptor], ss: &[Descriptor], extra_flags: u32) -> Result<Vec<u8>, NoDescriptors>;
pub fn strings_blob(lang: u16, strings: &[&str]) -> Result<Vec<u8>, InvalidStrings>;
pub struct ControlRequest { pub request_type: u8, pub request: u8, pub value: u16, pub index: u16, pub length: u16 }
impl ControlRequest { from_bytes, to_bytes, is_in, is_device_recipient, is_interface_recipient,
    is_standard, is_class, is_vendor, is_get_descriptor }
pub enum Event { Bind, Unbind, Enable, Disable, Setup(ControlRequest), Suspend, Resume, Unknown(u8) }

// ffs: ep0 and endpoint files
pub struct Ep0;
impl Ep0 {
    pub fn open(mount: &Path) -> io::Result<Self>;
    pub fn write_descriptors(&self, blob: &[u8]) -> io::Result<()>;
    /// primary (with the DisplayLink 0x5f descriptor) or, on EINVAL, fallback; true if primary was accepted
    pub fn write_descriptors_with_fallback(&self, primary: &[u8], fallback: &[u8]) -> io::Result<bool>;
    pub fn write_strings(&self, blob: &[u8]) -> io::Result<()>;
    pub fn state(&self) -> FfsState;              // bound, enabled, suspended; is_running()
    pub fn process<H: ControlHandler + ?Sized>(&mut self, h: &mut H, timeout: Option<Duration>) -> io::Result<usize>;
    pub fn read_events(&self, out: &mut Vec<Event>) -> io::Result<usize>;
    pub fn wait_readable(&self, timeout: Option<Duration>) -> io::Result<bool>;
}
pub trait ControlHandler {
    fn setup(&mut self, setup: &mut Setup<'_>) -> io::Result<()>;
    fn event(&mut self, _event: &Event, _state: FfsState) {}
    fn setup_failed(&mut self, _request: &ControlRequest, _error: &io::Error) {}
}
impl Setup<'_> {
    pub fn request(&self) -> &ControlRequest;
    pub fn write(&mut self, data: &[u8]) -> io::Result<()>;   // IN data stage, truncated to wLength
    pub fn read(&mut self, buf: &mut [u8]) -> io::Result<()>; // OUT data stage, one read, <= wLength
    pub fn read_vec(&mut self) -> io::Result<Vec<u8>>;        // wLength bytes
    pub fn ack(&mut self) -> io::Result<()>;                  // ZLP for IN, status stage for OUT with wLength 0
    pub fn stall(&mut self) -> io::Result<()>;
}
pub fn open_ep(mount: &Path, n: u8, dir: Direction, nonblocking: bool) -> io::Result<File>;

// aio: bulk OUT reads
pub const DL_QUEUED_READS: usize = 8; pub const DL_TRANSFER_SIZE: usize = 2 << 20;
pub struct BulkReader;
impl BulkReader {
    pub fn new(file: File, queued: usize, transfer_size: usize) -> io::Result<Self>;
    pub fn displaylink(file: File) -> io::Result<Self>;   // 8 x 2 MiB
    pub fn submit(&mut self) -> io::Result<()>;          // fill up to `queued`
    pub fn next(&mut self, timeout: Option<Duration>) -> io::Result<Option<Transfer<'_>>>;
    pub fn queued(&self) -> usize; pub fn stats(&self) -> BulkStats;
}
impl Transfer<'_> { pub fn data(&self) -> &[u8]; }

// configfs
pub struct Gadget;   // named(name) / new(path), list, ensure_created, set_ids(&DeviceIds), ids,
                     // set_strings(lang, manufacturer, product, serial), config(name), configs,
                     // ffs(name) -> Function, hid(name) -> HidFunction, functions,
                     // udc, bind(udc), unbind, remove (refuses while bound)
pub struct DeviceIds { id_vendor, id_product, bcd_device, bcd_usb, device_class, device_subclass, device_protocol } // ::USBKVM
pub struct Config;   // ensure_created, set_max_power, max_power, set_attributes, attributes,
                     // set_string, link(&Function), unlink, linked, unlink_all, remove
pub struct Function; // kind, instance, ensure_created, remove, ffs_ready
pub struct HidFunction; // Deref<Target = Function>: configure(&HidConfig), read_config, dev
pub struct HidConfig<'a> { subclass, protocol, no_out_endpoint, report_length, report_desc }
                     // ::boot_keyboard(), ::boot_mouse(), ::composite_mouse(&HidDescriptor)
pub mod attr;        // hex16, hex8, int, line, parse_hex, parse_int, parse_dev, lang_dir

// udc
pub fn names() -> io::Result<Vec<String>>; pub fn state(udc: &str) -> io::Result<String>; // "configured", "not attached"...
pub fn soft_connect(udc: &str, connect: bool) -> io::Result<()>;

// devutils
pub fn mount_functionfs(instance: &str, target: &Path) -> io::Result<()>; // EBUSY (mounted) is Ok
pub fn mount_functionfs_dev(instance: &str) -> io::Result<PathBuf>;      // /dev/<instance>
pub fn umount(target: &Path) -> io::Result<()>;
pub fn find_dev_path(major: u32, minor: u32) -> io::Result<Option<PathBuf>>;
pub fn read_mounts() -> io::Result<Vec<Mount>>; pub fn ffs_mounts(&[Mount], instance: &str) -> Vec<PathBuf>;

// hid
pub mod descriptors { BOOT_KEYBOARD, BOOT_MOUSE, ABSOLUTE_MOUSE, WHEEL } // keyboard key codes 0..=0xFF
pub struct LedsReport(pub u8);
pub struct HidDescriptorBuilder; pub struct HidDescriptor { bytes, reports, max_report_len } // report_id(kind)
pub fn composite_mouse_descriptor() -> HidDescriptor;
pub fn open_writer(&Path) -> io::Result<File>; pub fn write_report(&mut File, &[u8]) -> io::Result<()>;
pub fn read_leds(&Path) -> io::Result<Option<LedsReport>>;
```

Behaviour the daemon relies on:

- `BulkReader` owns `queued + 1` buffers. When a read completes, the spare
  buffer is submitted before the data is handed out, so the endpoint is back
  at 8 queued reads while the transfer is decoded; the `Transfer` borrow
  returns its buffer on the next `next()`. A failed read (`ESHUTDOWN`,
  `EINTR`, `ENOMEM`) is resubmitted at once and returned as `Err`; a failed
  submit keeps the buffers and is retried first on every later call.
- FunctionFS on Linux 6.18 (checked on the Pi): `io_submit` on an endpoint the
  host has not enabled waits in the kernel until it is enabled (a signal ends
  the wait, the reads then complete with `EINTR`). Errors arrive as
  completions, never from `io_submit`. The daemon opens ep1 non-blocking and
  queues reads only while the function is enabled: a read on a disabled endpoint
  then completes at once with `EAGAIN` instead of waiting.
- `Ep0::process` answers a SETUP the handler left unanswered with a ZLP (IN),
  the status stage (OUT with `wLength` 0) or a stall (OUT with a data stage,
  USB 2.0 9.2.7); an `Err` before any ep0 I/O stalls it; an
  `Err` from a data stage (`EIDRM`: cancelled by the host) abandons it.
  `EIDRM`, `EINTR` and `EAGAIN` on event reads yield no events. OUT data
  stages are read once and never retried, so events are not read as payload.
- The stock 6.18 kernel rejects the 0x5f vendor descriptor with `EINVAL`, so
  `write_descriptors_with_fallback` returns `false` there.
- Closing ep0 of a bound gadget makes the kernel unbind it.
- FunctionFS instance names are global: a second gadget cannot use `ffs.dl`
  while `usbkvm` exists. f_hid has 4 minors in all and `usbkvm` holds 3
  (`bkb`, `bms`, `cms`), so a second gadget gets only one HID function, and
  `/dev/hidgN` exists only while the gadget is bound.
- `examples/rstest.rs` is the Pi integration test: gadget `rstest`,
  `ffs.rstdl` mounted at `/dev/rstest-ffs`, the three HID functions one at a
  time, descriptors and strings, both ep1 AIO modes, then full removal, and
  it checks that `usbkvm` (UDC and state) is unchanged. Never bound to a UDC.

## displaylink

Public API (`crates/displaylink`). Pure logic plus the two decoder
drivers (threads, no I/O); builds and tests on macOS.

```rust
pub const FB_LEN: usize = 16 * 1024 * 1024 + 4096; // device memory incl. slack
pub const RAM_LEN: usize = 64 * 1024;              // registers at 0xc300
pub struct Device;
impl Device {
    pub fn new(edid: &Edid, max_width: u16, max_height: u16, max_pixels: u32) -> Self;
    // Commands: returns the bytes consumed (0: first command incomplete); marks dirty chunks.
    pub fn process(&mut self, stream: &[u8]) -> usize;
    pub fn process_until_sync(&mut self, stream: &[u8]) -> Step; // { consumed, sync }
    pub fn set_register(&mut self, address: u8, value: u8) -> bool; // true = frame sync
    // State.
    pub fn mode(&self) -> Mode; // width, height, base16, stride16, base8, stride8
    pub fn frame16(&self) -> Option<Frame16<'_>>; // width, height, stride (px), base, bytes; pixels() -> Option<&[u16]>
    pub fn framebuffer(&self) -> &[u8];           // all FB_LEN bytes (the replay hash)
    pub fn dirty(&self) -> &DirtyMap;
    pub fn dirty_mut(&mut self) -> &mut DirtyMap;
    pub fn take_events(&mut self) -> Events; // frame_syncs, mode_changed, tables_loaded, errors, last_error
    pub fn registers(&self) -> &[u8];
    pub fn ram(&self) -> &[u8]; pub fn tables_loaded(&self) -> bool;
    // USB.
    pub fn edid(&self) -> &[u8; 128]; pub fn set_edid(&mut self, edid: &Edid);
    pub fn vendor_descriptor(&self) -> VendorDescriptor; // bytes() -> [u8; 26], checksum() -> i32
    pub fn set_vendor_descriptor_supported(&mut self, supported: bool); // 0x06 flag bit 0
    pub fn control(&mut self, req: &ControlRequest, data_out: &[u8]) -> ControlReply; // In(Vec<u8>) | Out | Unhandled
}
impl ControlRequest { pub fn wants_out_data(&self) -> bool; } // read wLength bytes from ep0 first
pub struct DirtyMap; // mark, all/set_all, is_empty, words, first_word/end_word, bits, clear
pub struct Edid;     // fields; Edid::usbkvm() = the device's EDID; bytes() -> [u8; 128]
pub fn ends_with_frame_sync(transfer: &[u8]) -> bool;
pub fn only_frame_sync(transfer: &[u8]) -> bool;
pub mod replay { pub fn transfers(recording: &[u8]) -> impl Iterator<Item = Recorded<'_>>; pub fn record(..); }

// Decoding under the lock shared with the publisher.
pub struct SharedDevice; // new(Device) -> Arc<Self>, lock() -> MutexGuard<Device>, into_inner()
pub trait Observer: Send + Sync {
    // Decoder thread, lock held, right after register 0xff was set non-zero.
    // Decoding waits until it returns: the frame is exactly the one at the sync.
    fn frame_sync(&self, device: &mut Device);
    // After each transfer, without the lock.
    fn transfer_processed(&self, info: TransferInfo); // ends_with_sync, only_sync, bytes, ahead, apply_ns, decode_ns
}
pub struct SequentialDecoder; // new(shared, observer); submit(&[u8]); carried(); discard_carry(); overflows
pub struct ParallelDecoder;   // new(shared, workers, observer); submit(&mut self, &[u8]); flush(); discard_carry(); stats() -> ParallelStats { ahead, sequential }
```

Notes:

- Parallel decoding uses `dldecode::par::Par::with_sink`: the commit thread
  hands each transfer to a `Sink` that locks the device for the whole
  transfer, copies the workers' Comp16 pixels with safe slices and runs every
  other command through `Device::process`. A worker stops decoding a transfer ahead once
  its Comp16 pixels would pass 4 MiB (a 1920x1080 frame fits); that
  transfer is applied whole on the commit thread.
  The buffers of applied transfers (the copy, the pixels, the op list) are used
  again for the next ones, at most 8 MiB of them, and freed after 2 s without a
  large transfer.
- The only `unsafe` is the call into `dldecode::comp16` (bounds asserted).
- Carry, the same in both decoders (`dldecode::par::MAX_CARRY`): bytes left
  by a transfer, also a whole transfer holding only the start of a command,
  are put in front of the next one; more than 64 KiB is dropped (counted in
  `SequentialDecoder::overflows`). When a read fails because the host disabled
  the function, the receive loop drops them (`discard_carry`): the host starts
  over with a new command.
- `dldecode::Tables::build` panics on a table outside 16..=4096 nodes or with
  a jump past it (`Device` validates LoadDecompTable before building), so
  `comp16`'s unchecked row reads stay inside the tables.
- Fill16 (0xaf 0x69) values are RGB565 big-endian like Write16 and RLX16
  pixels and are stored little-endian.
- A decode error (unknown command, Comp before any table, invalid table)
  drops the rest of the transfer and is reported in `Events`.
- Comp8 is only walked, never written: only the 16-bit plane is shown. The
  publisher shows the mode's width, read through `Frame16::stride`.
- The EDID's monitor name is followed by zero bytes, not by the line feed and
  spaces of the EDID spec.

## usbkvm

Library plus a thin binary (`src/main.rs` installs the counting allocator and calls
`usbkvm::main()`). Public API:

```rust
pub fn main() -> ExitCode;                          // the binary
pub async fn run(options: cli::Options, recorder: Option<Arc<Recorder>>) -> Result<()>;
pub async fn run_until(options, recorder, shutdown: impl Future<Output = ()>) -> Result<()>;
pub fn create_platform(options: &cli::Options) -> Result<backend::Platform>; // replay or USB
pub async fn start_server(options: &cli::Options, parts: app::Parts) -> Result<(Arc<App>, Vec<SocketAddr>)>;
pub fn parse_options(args: &[&str]) -> Result<cli::Options, clap::Error>;
```

Modules: `cli` (flags, short names, defaults and validation, `--replay`),
`http` (routing, `/kvm/*`, listeners), `agent` (`/api/agent/v1`, key names,
keyboard layouts from the embedded `kvm/kbd/*.json` for typing text (`--keyboard-layout`),
screenshots, waits, changed rectangles), `auth` (the optional password set from the
web UI, a PBKDF2 hash in `--password-file`; in-memory sessions for the lock screen's cookie, HTTP Basic for agents), `wifi` (saved Wi-Fi networks and scans through `--nmcli`, and the setup
access point of `--setup-ap` when none is connected, on its own `uap0` interface so a network is tried while it stays on),
`events` (long-poll queues), `hid` (report state and building; absolute positions are
mapped into `content`'s area), `content` (the desktop's area of the frame inside the pure
black bars Windows adds when it duplicates a desktop of another shape), `mirror` (the check
that keeps Windows' main screen on UsbKVM, below),
`tls` (certificate load or create, rustls config), `assets` (embedded UI), `logger`
(debug toggle, `log` bridge, statistics line), `recording` (`USBKVM_DL_RECORD`),
`replay` (`--replay`), `api_types` (the `usbkvm-api` crate, re-exported), `pipeline` (decoder, publisher, frame store, encoders and hubs:
`Screen`, `Video`, `StatisticsSource`), `usb` (Linux: the gadget, HID and UDC:
`Gadget`, `HidDevice`, `Usb`), `fake` (in-memory backends for the tests), `backend`
(the traits below).

Startup order (`main` and `run_until`): recording from `USBKVM_DL_RECORD`, SIGUSR1 debug toggle, parse, platform, certificate (load or
create), listeners bound, `Gadget::configure`, statistics logger, `Gadget::start`,
receive loop thread (an error, a panic or an unexpected return ends the process with `abort`), `--attach` binds the UDC
after 1 s, control loop until it returns or SIGTERM/SIGINT; on stop the USB control loop unbinds the
UDC while it still reads ep0 events, then the process exits (with a capture running, once its
queue is on the disk, 10 s at most).

Web assets: `build.rs` embeds `target/web` (build it first with `cargo xtask web`; the build
fails with that hint otherwise), served at their relative paths (`kvm/viewer.html`), text
with `charset=utf-8` and `viewer_bg.wasm` as plain `application/wasm` (streaming
compilation needs exactly that); `--web-dir` files come first. A client that takes gzip
gets the `.gz` copy next to the file (`Content-Encoding: gzip`, `Vary: Accept-Encoding`),
and every asset has an `ETag` and `Last-Modified`, so a page reload revalidates with 304
instead of downloading the UI again (`Cache-Control: no-cache`). `build.rs` also hashes
`crates/usbkvm-api/src` into `usbkvm --version` (`api <hash>`, `cargo xtask api-hash`), so
`cargo xtask deploy --web` publishes only a web UI built against the running daemon's types.

### Integration traits (`crates/usbkvm/src/backend.rs`)

`pipeline` and `usb` implement these on the real crates; `create_platform` returns them
(`--replay`: the pipeline with a replay gadget, a recording HID and an always configured
UDC; otherwise the USB gadget, Linux only).

```rust
pub struct Platform {
    pub screen: Arc<dyn Screen>, pub video: Arc<dyn Video>, pub hid: Arc<dyn HidDevice>,
    pub usb: Arc<dyn Usb>, pub stats: Arc<dyn StatisticsSource>, pub gadget: Box<dyn Gadget>,
}

pub trait Screen {                       // video::FrameStore + Publisher
    fn size(&self) -> (u32, u32);
    fn seq(&self) -> u32;                // frame update count
    fn with_frame(&self, f: &mut FrameVisitor<'_>); // (rgb565 pixels, w, h, seq) under the frame lock
    fn change_since(&self, since: u32, region: Option<Rect>) -> Change;
    fn changed_rects_since(&self, since: u32) -> Option<Vec<Rect>>; // None: older than the 64-update history
    fn wait_for_update(&self) -> BoxFuture<()>;  // next published change; signals demand
    fn flush(&self) -> BoxFuture<()>;            // publish pending changes (caller caps 500 ms)
}
pub trait Video {                        // video hubs and encoders
    fn encode_rgbx_jpeg(&self, rgbx: &[u8], w: u32, h: u32, quality: u8) -> Vec<u8>; // 4:4:4
    fn subscribe_rects(&self, settings: EncoderSettings) -> Option<PacketStream>; // wire format bytes; None above 4 settings
    fn h264_available(&self) -> bool;
    fn subscribe_h264(&self) -> PacketStream;
    fn request_h264_keyframe(&self);
}
pub trait HidDevice {                    // usbg
    // Opens /dev/hidgN of a function. A mouse function that is not the active one becomes
    // it first (a UDC unbind and rebind: a re-plug) only when may_switch; otherwise
    // PermissionDenied, checked under the same lock as the switch.
    fn open(&self, f: HidFunction, may_switch: bool) -> io::Result<Option<Box<dyn HidWriter>>>; // None: no node
    fn absolute_mouse_active(&self) -> bool;
}
pub trait HidWriter { fn write_report(&mut self, report: &[u8]) -> io::Result<()>; }
pub trait Usb {                          // usbg
    fn udc_state(&self) -> io::Result<UdcState>;
    fn gadget_bound(&self) -> io::Result<bool>;
    fn bind(&self) -> io::Result<()>;
    fn soft_connect(&self, connect: bool) -> io::Result<()>; // a disconnect is noted in /run/usbkvm.detached
    fn display_enabled(&self) -> bool;   // DisplayLink function enabled by the host
    fn host_driver(&self) -> HostDriver; // what the host's DisplayLink driver showed of itself
}
pub trait StatisticsSource { fn snapshot(&self) -> Statistics; } // statistics line counters, ns
pub trait Gadget {                       // usbg + displaylink + video publisher
    fn configure(&mut self) -> Result<()>;                         // ConfigFS gadget and functions
    fn start(&mut self, hooks: app::Hooks) -> Result<GadgetLoops>; // ep0, decoder and publisher; returns the loops
}
pub struct GadgetLoops { pub receive: Box<dyn FnOnce(StopToken) -> Result<()> + Send>,
                         pub control: Box<dyn FnOnce(StopToken) -> Result<()> + Send> }
pub trait TransferSink { fn process(&mut self, transfer: &[u8]); } // replay feeds the decoder here
```

The gadget reports back through `app::Hooks`: `usb_state(UdcState)` on every FunctionFS
state change (publishes `usb/state` when attached-ness changes; on `Configured` it also
releases input left held after a HID report timed out or found the host gone (a bus reset, no
device node), which every keyboard or mouse batch
also does first: a host in S3 keeps USB configured), `keyboard_leds(u8)` for
each LED report read from `bkb`, and `record(&[u8])` for each bulk transfer. The server
keeps the HID report state and builds the reports (boot keyboard 8 bytes, boot mouse 4,
absolute mouse report 1 of 6 bytes and wheel report 2), so `HidDevice` only writes bytes.
The absolute mouse spans the host's desktop, which Windows maps to its main display: with a
duplicated desktop of another shape (4:3 on the 16:9 screen) the frame has black bars, and
`HidController::content_area` finds the area between them (at most every 250 ms for a
changing frame, on a blocking thread while pointer moves use the last area, up to 1 s old),
so positions in screen pixels land where they are on screen. A position is sent as the middle
of its pixel, `(2 * p + 1) * 32767 / (2 * size)`: hosts truncate when they map it back, so a
pixel's edge would land on the pixel before it.

`mirror::supervise` (started by `run_until`) keeps the host's main screen on UsbKVM. While
the UDC is configured, the display enabled, the absolute mouse active and the host's
DisplayLink driver is Windows' (`Usb::host_driver`: EDID reads at `wIndex` 0x10a1 or the
second encryption key, which Linux's `udl` and `udlfb` never use; reset when the host
unbinds the function, so not known after a restart in place until the host reads the EDID
again), it asks for the screen to be published every second (with no viewer nobody else does), waits 8 s after the display is enabled or resized, until the frame has been still for a second (a screen saver or a
video would change the screen near the points anyway) and until no agent batch runs and no key
or button is held, then moves the
pointer to two points of the desktop's area and looks for the cursor there. A probe after
which more than a quarter of the screen changed (a screen saver ending at the move) tells
nothing and is repeated 8 s later, at most ten times. When the cursor does not show, Windows
extends its desktop onto UsbKVM: it presses Win+P, Home, Down, Enter, Esc (Duplicate in the
Project menu, whatever the current mode), checks again 8 s later and gives up after three
switches in the USB connection (a switch turns the display off and on, which schedules the
next check but keeps the count). An all black frame is the lock screen of an extended desktop, where Win+P works
only once the curtain is up: the switch then starts with Ctrl twice, 1.6 s apart (the first
wakes the display, the second lifts the curtain to the sign-in screen), and is tried once
per connection, since if the menu did not open Enter would reach the password box. Windows keeps the choice
per set of displays, so a PC needs it once.
Only an explicit mouse type change (a `/kvm/pointer` reset, what the web UI's menu sends)
with `--allow-replug` may switch the mouse function; any other mouse batch for the other
function gets `PointerResult::SwitchRefused` with nothing sent, and `/kvm/usb/detach` needs
the flag too, so neither a stale tab nor the agent API's cleanup can re-plug the device.
Agent batches hold `agent_lock` until their response is built, or, when their client leaves,
until what they pressed is released. A report being written then still goes out: its thread
keeps the report state locked until it ends (at most 1 s), so the release comes after it. Agent screenshots copy the region as RGB565 under the
frame lock, then downscale and convert it row by row on one blocking job that holds the
capture permit until the encode ends.
`--replay` uses `replay::ReplayGadget` with `pipeline::DecoderSink`: the recording
(mapped, not read) goes through the real decoder (`--decode-workers`), publisher and
encoders at its recorded pace (`USBKVM_REPLAY_SPEED=max`: as fast as possible), looping
(`USBKVM_REPLAY_ONCE=1`: one pass, then the last frame stays). After the first pass it
prints the pass time and the framebuffer SHA-256 (the decoder parity check).

### USB gadget (`crates/usbkvm/src/usb.rs`)

Gadget ids `DeviceIds::USBKVM`, strings
UsbKVM/UsbKVM/123456, config `c.1` (MaxPower 500) with `ffs.dl` (mounted at
`/dev/dl`), `hid.bkb` and `hid.cms` linked, `hid.bms` configured but linked only when a
client uses the boot mouse (unbind, swap the links, rebind). FunctionFS descriptors for full and high speed with
`ALL_CTRL_RECIP | CONFIG0_SETUP`: interface (class 0xff, string 1), the 0x5f vendor
descriptor and bulk OUT ep1 (512); on `EINVAL` the same without the vendor descriptor,
reported in the 0x06 device flags. EDID, checksum, flags and the 0x5f descriptor are
answered from copies taken at start, without the device lock the decoder holds; the RAM
requests go to `displaylink::Device::control` (OUT data read first; unknown encryption
keys logged); unhandled ones get the FunctionFS default (ZLP or status stage). Mouse
switching rebinds whenever the gadget was bound, also after a failed relink. Each FunctionFS state change updates bound/enabled and
reports the UDC state to `Hooks::usb_state`. While the function is
enabled and bound, the receive loop keeps 8 reads queued and takes each transfer (the reader
has already queued the next read), records it and hands it to the decoder; read errors are
resubmitted by `BulkReader` and logged at most every 5 s (ESHUTDOWN only with debug
logging), decode errors arrive as device events and are logged by the pipeline. The
keyboard LED monitor reads `hid.bkb`'s node on its own thread. On stop the receive loop
keeps the reads queued until the control loop has unbound the UDC. Statistics: `DL I/O` is
the time in `BulkReader::next` (waiting for reads).

Restart in place (`usb/restart.rs`; SIGUSR2, sent by `usbkvm --reload`, the unit's
ExecReload): after a transfer that ends on a frame sync (at once while the host has the
function disabled), the receive loop stops queueing bulk reads and applies what the queued
ones bring as they complete, so the exec happens with no read queued or unread: the
controller NAKs what the host sends and the host sends it again to the next process, nothing
is lost. A host with nothing to draw sends nothing: after 1 s without a transfer it goes on
with the reads still queued, which the exec cancels (best effort: it takes what completed
right before the exec and then starts over, so only a transfer sent in the microseconds
before the cancel is lost, or one the host left unfinished for longer than the silence,
whose packets the armed read may hold without a completion; a part of one makes the next
process's first transfer fail to decode, and that process re-plugs the device so the host
redraws, unless it was re-plugged less than 5 minutes ago, deciding under the same
`/run/usbkvm-replug.lock` as the deploy's restarts; a whole small update stays unseen until
the host draws there again). Then it freezes the HID controller (the last reports go along, once an agent has released the
keys and buttons it holds, as the next process would not do it), takes the lock the
control loop holds around each batch of ep0 events and the signal lock (`HANDOVER`), reads
the FunctionFS state, writes the handover version, the HID reports, the keyboard LEDs, whether
agents are paused (`App::freeze`), the part of a command the decoder carries (`Par::carry`) and `Device::save_state` (flag, decompression table, the
16 MiB memory, then the RAM and the applied mode) to a memfd, takes `SPAWN_LOCK` for writing
(no nmcli or iw spawned then inherits the files) and calls `execve` on `/usr/bin/usbkvm` with
the memfd, ep0 and ep1 inheritable and `USBKVM_RESUME` naming them with the FunctionFS state.
The new process takes them in `main` before any thread starts, skips the ConfigFS setup, the
descriptor writes and `--attach`, restores the input state and the device, hands the carried
bytes to its decoder before any transfer, queues the reads and only then serves HTTP: the
function stays bound, so the host sees no re-plug. Signals (SIGTERM, SIGINT, SIGUSR1,
SIGUSR2) are blocked in every thread and taken by one thread from a signalfd under the signal
lock, so one sent during the handover stays pending for the next process (a SIGTERM taken
before it stops it instead). It never restarts while the daemon stops or a capture is
written; when the host does not end a frame and pause, or a keyboard or mouse batch runs,
for 25 s, or the exec fails, it queues its reads again and goes on (the message says
which it waited for). The outcome goes to `/run/usbkvm.restart` (`taken over <pid>` or `skipped: ...`).
The daemon acts on SIGUSR2 only when `/run/usbkvm.reload` names it (written by `usbkvm
--reload` after its checks), so a unit that still sends the signal directly cannot bypass
them. The receive loop queues reads only while the host has the function enabled, on a
non-blocking ep1 (a read queued on a disabled endpoint fails at once instead of waiting in the
kernel for the host), so it is always free to restart.

`usbkvm --reload <pid>` (`usb/reload.rs`) runs the installed build: it restarts the daemon in
place only when the running build hands over in the same version (its `--self-test` prints
`restart-in-place=N`) and the launch directives of the unit and drop-ins the daemon started
with (`usbkvm --record-start`, an `ExecStartPre`, saves the unit's files in `/run/usbkvm.unit`
and the unit alone in `/run/usbkvm.service`, for this InvocationID and only when nothing waited
for a daemon-reload) give the same process lines as the files on disk: every line but `[Unit]`,
`[Install]` and the `[Service]` directives that only manage starts, stops and restarts, each
file read as systemd v257 reads it (comments first, one byte order mark, continued lines,
blanks), each line with its section (a file with a carriage return or NUL byte compared
whole), with the same service manager environment (`systemctl show-environment`, also
recorded), no unit change waiting for a daemon-reload and neither an `EnvironmentFile` nor
`PassEnvironment` (as systemd parsed them);
then it writes the request, sends SIGUSR2, waits for the status and switches the web UI to the
`.next` link beside the daemon's `--web-dir`. Otherwise the reload fails and nothing changes.
`usbkvm --self-test` runs the WebRTC cryptography once (a DTLS handshake in memory and the
SRTP ciphers).

Host reboots: when Windows resets the bus at boot, after the firmware enumerated the
device, the Pi's dwc2 controller times out stopping the OUT endpoints
(`dwc2_hsotg_ep_stop_xfr: timeout GINTSTS.GOUTNAKEFF`) and never finishes another
enumeration; Windows gives up and the UDC stays "not attached". A soft disconnect or a
service restart does not clear it; rebinding the dwc2 platform driver did once and
oopsed the kernel the next time. `systemd/usbkvm-recover.timer` reboots the Pi (forced,
without stopping services, which once hung on the wedged controller) after 30 s
of "not attached" with a high-speed enumeration in the kernel log of the last 15 minutes (at most every 10 minutes;
a Pi without a host is left alone, and so is one whose service is stopped or whose USB was
disconnected from the web UI, which `/run/usbkvm.detached` marks). Windows has dropped the device by then, so it is a
first plug, not a second re-plug. `crates/usbkvm/tests/recover.rs` runs the unit's scripts on
a temporary tree. `systemd/usbkvm-watchdog.conf` arms the hardware
watchdog so a kernel hang resets the Pi.

## Video crate (`crates/video`)

No dependency on the other crates; `log` for errors, `libc` on Linux for the V4L2
ioctls, mmap and poll. libturbojpeg is linked statically from `libturbojpeg.a`
(Debian `libturbojpeg0-dev`, or `TURBOJPEG_LIB_DIR`); the binary needs no
`libturbojpeg.so`. The V4L2 encoder (`src/v4l2.rs`) declares the structs and ioctl
numbers of `linux/videodev2.h` it uses, and a test pins their sizes, offsets and
numbers to the arm64 kernel header; it handles the bcm2835 firmware quirks. On the
Pi `video_bench hw` gives the numbers in `docs/results.md` and `video_bench bars`
shows which YCbCr matrix the firmware converts with. Off Linux the V4L2
calls fail with `ENODEV`.

### Decoder side

```rust
pub struct Frame16<'a> { pub width, pub height, pub stride /* pixels */: usize,
    pub pixels: &'a [u16], pub base_offset: usize /* byte address of pixels[0] */ }
pub enum Written<'a> { All, Chunks(ChunkMap<'a>) }
pub struct ChunkMap<'a> { pub bits: &'a [u64], pub first_word: usize, pub end_word: usize }
// one bit per 64 bytes of device memory (displaylink::DirtyMap::bits/first_word/end_word)
pub trait FrameSource: Send {
    fn frame16(&self) -> Option<Frame16<'_>>;   // None: mode not set up
    fn written(&self) -> Written<'_>;           // All after a geometry/table change
    fn clear_written(&mut self);
    fn mark_all_written(&mut self);
}
pub trait SourceLock: Send + Sync + 'static {   // the device lock the decoder holds
    fn with_source(&self, f: &mut dyn FnMut(&mut dyn FrameSource));
}
impl<S: FrameSource + 'static> SourceLock for Mutex<S>;
```

Decoder contract (also the parallel decoder's commit thread): apply each
transfer holding the lock; at every frame sync (register 0xff set non-zero)
call `publisher.on_frame_sync(&mut view)` on that thread with the lock held;
after releasing it call `publisher.on_transfer_processed(ends_with_frame_sync,
only_frame_sync)`. At a sync the publisher reads the device through the
`&mut` it is lent while the decoder blocks in `on_frame_sync`, so the lock is
never released mid-transfer.

Wiring with `displaylink` in the `usbkvm` crate (local types for the orphan
rule; `Device` and `FrameSource` are both foreign there):

```rust
struct View<'a>(&'a mut displaylink::Device);
impl FrameSource for View<'_> {
    fn frame16(&self) -> Option<video::Frame16<'_>> {
        let f = self.0.frame16()?;
        // The mode's width, read through the line stride; a width register that does not
        // fit the stride (0 or wider) publishes the whole stride instead.
        let stride = f.stride as usize;
        let width = if (16..=stride).contains(&(f.width as usize)) { f.width as usize } else { stride };
        Some(video::Frame16 { width, height: f.height as usize, stride, pixels: f.pixels()?, base_offset: f.base })
    }
    fn written(&self) -> Written<'_> {
        let d = self.0.dirty();
        if d.all() { Written::All } else {
            Written::Chunks(ChunkMap { bits: d.bits(), first_word: d.first_word(), end_word: d.end_word() }) }
    }
    fn clear_written(&mut self) { let d = self.0.dirty_mut(); d.clear(); d.set_all(false); }
    fn mark_all_written(&mut self) { self.0.dirty_mut().set_all(true); }
}
struct DlLock(Arc<displaylink::SharedDevice>);
impl SourceLock for DlLock {
    fn with_source(&self, f: &mut dyn FnMut(&mut dyn FrameSource)) { f(&mut View(&mut self.0.lock())) }
}
// displaylink::Observer for the publisher:
fn frame_sync(&self, device: &mut Device) {
    self.publisher.on_frame_sync(&mut View(device));
}
fn transfer_processed(&self, info: TransferInfo) {
    self.publisher.on_transfer_processed(info.ends_with_sync, info.only_sync);
}
```

### Publisher and frame store

```rust
pub struct FrameStore;                          // shared as Arc<FrameStore>
impl FrameStore {
    pub fn new(max_pixels: usize, width: usize, height: usize) -> Arc<FrameStore>;
    pub fn lock(&self) -> FrameGuard<'_>;       // blocking; frame lock before the device mutex
    pub fn update_count(&self) -> u32;          // "seq", wraps; lock-free
    pub fn size(&self) -> (usize, usize);       // lock-free
    pub fn request_update(&self);               // asks the publisher (it diffs on demand)
    pub fn update_waiter(&self) -> UpdateWaiter; // next change; also requests one
    pub fn changed_since(&self, since: u32, region: Option<(i64, i64, i64, i64)>) -> ChangeSince;
    pub fn create_client(self: &Arc<Self>, changed: Option<Arc<dyn Fn() + Send + Sync>>) -> Client;
    pub fn set_update_requested(&self, cb: Option<Arc<dyn Fn() + Send + Sync>>); // Publisher sets it
}
impl FrameGuard<'_> { pub fn width(&self); pub fn height(&self); pub fn pixels(&self) -> &[u16];
    pub fn update_count(&self) -> u32; pub fn copy_rect(&self, Rect, &mut [u16]);
    /* publisher only: */ pub fn pixels_mut(&mut self); pub fn resize(&mut self, w, h);
    pub fn update(&mut self, &DirtyTiles, Option<Instant>); }
pub struct ChangeSince { pub changed: bool, pub update_count: u32, pub last_change: Option<Instant> }
impl UpdateWaiter { pub fn wait_timeout(&self, Duration) -> bool; pub fn is_done(&self) -> bool }
impl Future for UpdateWaiter { type Output = (); }
impl Client { pub fn take_updates(&self, &FrameGuard, into: &mut DirtyTiles) -> (bool, Option<Instant>) }

pub struct Publisher<L: SourceLock + ?Sized>; // thread "frame publisher", stops on drop
impl<L> Publisher<L> {
    pub fn new(source: Arc<L>, store: Arc<FrameStore>, options: PublisherOptions) -> Self;
    pub fn on_transfer_processed(&self, ends_with_frame_sync: bool, only_frame_sync: bool);
    pub fn on_frame_sync(&self, source: &mut dyn FrameSource);
    pub fn flush(&self) -> FlushWaiter;         // wait_timeout(Duration) -> bool, or .await
    pub fn partial_diff_checks(&self) -> (u64, u64);
}
pub struct PublisherOptions { pub wait_for_frame_syncs: bool, // --frame-sync, default on
    pub always_full_diff: bool,    // USBKVM_FULL_DIFF=1 (Default reads the env)
    pub check_partial_diffs: bool } // USBKVM_PUBLISH_CHECK=1
pub fn publisher::copy_written(..) -> CopyResult; pub fn publisher::copy_changed(..) -> bool;
pub struct DirtyTiles; pub struct Rect { pub x, pub y, pub width, pub height: usize }
```

Timeouts and rules: syncs count while they come
at least every 200 ms; wait for one (1.5 intervals + 5 ms, at most 80 ms)
unless the last transfer ended with one; publish anyway after 8 ms without a
transfer; the decoder waits at most 200 ms at a sync for the publisher to
start. Sync-only transfers do not mark the frame dirty. Partial diffs come
from `written()`, with a full compare on `Written::All`, when more than half
of the plane was written, with `always_full_diff`, and after a resize.
`flush` also waits for a publish already running, so a screenshot shows the
newest change.
The decoder sets both flags once a transfer is applied, with
`displaylink::ends_with_frame_sync` on what was applied and `only_frame_sync` on
the whole stream (with any bytes carried into it); a sync that applies another
mode is not sync-only.

### Encoders, streams and wire formats

```rust
pub trait FrameEncoder: Send {
    fn content_type(&self) -> &'static str;
    fn max_encoded_len(&self, w: usize, h: usize) -> usize;
    fn encode(&mut self, pixels: &[u16], w: usize, h: usize, stride: usize, out: &mut Vec<u8>) -> io::Result<usize>; // appends
}
pub struct EncoderSettings { pub quality: u8, pub subsampling: Subsampling, pub input: JpegInput }
// Default q80 4:2:0 Yuv; normalize(), create_encoder().
// normalize: Yuv with 4:4:0 becomes Rgbx. usbkvm::settings re-exports these three types.
pub enum JpegInput { Yuv, Rgbx }                // JpegInput::parse("yuv"|"rgbx")
pub enum Subsampling { S444, S422, S420, Gray, S440 } // parse(), name() ("420", "Gray")
pub struct JpegFrameEncoder;
pub mod jpeg { Compressor::{new, compress_rgbx, compress_yuv_planes}, Decompressor::{new, header, decompress_rgbx}, buf_size }
pub mod yuv { PlaneSizes, convert, rgb565_row_to_rgbx, rgb565_to_rgbx }
pub mod v4l2 { V4l2Encoder::{is_available, open, begin_frame, pending_frame, finish_frame, encode}, V4l2Options, DEFAULT_DEVICE } // RGB565 to H.264

pub struct RectStreamHub;                       // Clone; new(Arc<FrameStore>)
impl RectStreamHub { pub fn subscribe(&self, EncoderSettings) -> Option<RectSubscription>; /* None above 4 settings */ pub fn active_groups(&self) -> Vec<EncoderSettings>; }
impl RectSubscription { pub fn next(&self) -> impl Future<Output = Option<RectPacket>>;
    pub fn next_blocking(&self, Option<Duration>) -> Option<Option<RectPacket>>; } // drop = leave
pub struct H264Hub;                             // Clone; new(Arc<FrameStore>, H264Options { bitrate: 6_000_000, fps: 30, device })
impl H264Hub { pub fn is_available(&self) -> bool; pub fn subscribe(&self) -> H264Subscription;
    pub fn request_key_frame(&self); pub fn viewers(&self) -> usize; }
impl H264Subscription { pub fn next(&self) -> impl Future<Output = Option<H264Packet>>; pub fn next_blocking(..); }
// RectPacket / H264Packet: Clone + AsRef<[u8]> + Deref<[u8]> (the bytes to send;
// Bytes::from_owner(packet) for hyper), source_timestamp(); H264Packet: key_frame(), sequence(), access_unit()
pub mod wire { rect_header, parse_rects, h264_nal_types }
pub mod stats { pub fn totals() -> VideoStats } // counters since the start, ns
pub mod sync { pub fn block_on(..); pub fn block_on_timeout(..) }
pub mod synthetic { SyntheticSource } // FrameSource for tests and tools
```

The encode threads ("rect stream", one per settings group; "h264 stream")
are plain threads; `next()` futures work with any executor. Rect stream: one encode per change and group, one packet
slot per viewer, skipped tiles re-sent with its next packet, a joining viewer
gets the full screen, images of up to 4096 pixels use quality 95 or more and 4:4:4 (except gray). H.264: one encoder, frames on change and once a second
while the screen stays still (browsers ask for a keyframe after 3 s without one), IDR on join/request/overflow (queue of 4) at most once per second,
the next frame requested from the publisher while the VideoCore encodes, the
encoder closed when the last viewer leaves, viewers ended after 3 failed
encodes in a row.

Wire bytes (unit-tested): rect records `u16 screenW, screenH, x, y; u32 len`
then the JPEG. An H.264 packet is one Annex B access unit. `crates/webui/src/video/mjpeg.rs` drops the stream if one rect image exceeds
8 MiB. At most `rects::MAX_GROUPS` (4) JPEG settings have an encode group at a time
(each is a thread and an encoder); `/kvm/screen.mjpeg` answers 503 for a fifth.

The `usbkvm::backend` traits map onto this API (`crates/usbkvm/src/pipeline.rs`): `Screen` on `FrameStore` and
`Publisher` (`with_frame` = `lock()`, `wait_for_update` =
`Box::pin(store.update_waiter())`, `flush` = `Box::pin(publisher.flush())`,
`change_since` = `changed_since` with `last_change.unwrap_or_else(Instant::now)`);
`Video` with `subscribe_rects`/`subscribe_h264` as
`futures_util::stream::unfold(subscription, |s| async move { let p = s.next().await?; Some((Bytes::from_owner(p), s)) })`,
`encode_rgbx_jpeg` with `jpeg::Compressor::new(q, Subsampling::S444)` and
`compress_rgbx`.

For the HTTP layer: the `X-Jpeg-Quality` and `X-Jpeg-Subsampling` headers
give the normalized settings; `FrameStore::lock` blocks (up to about 100 ms while the
publisher waits for a sync), so copy frames from a blocking thread; flush the publisher
(500 ms at most) before agent screenshots and reads; `/kvm/screen.webrtc` answers 404
unless `--h264 on` and `H264Hub::is_available`.

WebRTC (`crates/usbkvm/src/webrtc.rs`): the browser posts its SDP offer (receive-only
video) to `/kvm/screen.webrtc`; the response starts with the answer (u32 length, then the
SDP) and stays open while the session runs, inside the same grant check as the other
streams, so the session ends with the request and the request with the session. One
session is one str0m `Rtc` (ICE-lite, DTLS 1.2, SRTP, H.264 Constrained Baseline in
packetization mode 1, playout delay 0) on its own UDP socket, bound to the Pi's address
the browser reached over HTTP (over IPv6, the IPv4 address of that interface), fed with
the H.264 hub's access units once connected, so the first is the keyframe of a joining
viewer. PLI and FIR ask the hub for a keyframe; NACKs are answered from str0m's buffer
(2000 packets). At most 4 sessions; one ends after 15 s without connecting or 12 s
without a packet from the browser. str0m's own crypto providers pull in aws-lc (C), so
`webrtc/crypto.rs` provides one: DTLS from dimpl's RustCrypto backend, the certificate
from rcgen, AES-GCM, SHA and HMAC from ring, AES-CTR from `aes`.

Pi results of `examples/video_bench.rs` and the replay runs are in
`docs/results.md`.

## Verification

- Decoder: framebuffer SHA-256 on the recorded Windows scroll
  (`/var/tmp/dl-scroll-40m.bin` on the Pi) is `009A284BC921B943` with Comp8
  skipped, sequential and parallel (`displaylink/tests/decoders.rs` checks it
  with `DL_RECORDING=<file>`).
  The Fill16 byte swap leaves it unchanged (rechecked 2026-11-25).
- Replay: `usbkvm --replay <recording>` runs the whole daemon (decoder,
  publisher, encoders, HTTP, agent API, web) from a recording instead of USB, on
  any port and without touching the gadget, so the web UI and API can be tested
  end to end on the Pi next to the live service, in a Linux container or on macOS.
- Wire formats: the rect stream, events and JSON bodies are
  unit-tested (`video/src/wire.rs`, `usbkvm/tests`), and the web UI uses the same Rust
  structs (`usbkvm-api`).
- WebRTC: `usbkvm/tests/webrtc.rs` runs a str0m client against the daemon over UDP on
  localhost (offer, answer, ICE, DTLS, SRTP) and checks that access units arrive whole
  with playout delay 0 and that the session ends with its request.
- USB: ConfigFS and FunctionFS setup is tested on the Pi with
  `usbg/examples/rstest.rs`, a second gadget that is never bound to the UDC.
- Deploy scripts: `cargo test -p xtask -- --ignored` runs what `cargo xtask deploy` runs on
  the Pi in a container with a fake daemon and systemctl (`xtask/src/deploy/fake_pi.sh`).
- Live: `cargo xtask deploy`, which restarts the daemon in place, or re-plugs USB once, at
  least 5 minutes after the last time, and waits for the host to take the display.

## Build

`cargo xtask build-pi` runs a Docker build (its recipe is in `xtask/src/pi.rs`, the
context is the repository minus `.dockerignore`): a stage on the build machine's platform builds
`target/web` (the wasm32 target and the wasm-bindgen CLI of the version in `Cargo.lock`), a
Rust stage (arm64, glibc 2.36, `-C target-cpu=cortex-a53`) builds the
`usbkvm` binary with static libturbojpeg and checks that it links nothing beyond
glibc and libgcc. Both stages keep compiled dependencies in BuildKit's cache and rebuild the
workspace's own crates every time. `cargo xtask deploy` runs that build and installs it after `usbkvm --self-test` passed on the
Pi, and restarts in place (`systemctl reload`). When the reload fails it restarts the service
(a re-plug, at most every 5 minutes: it waits until then). The build saved for `--rollback`
is the running one, with the unit it started with (`/run/usbkvm.service`) and the web UI
published with `--web` it serves, if any (a binary deploy goes back to the embedded one); a daemon whose start left no such copy (an older unit, or unit edits not loaded)
leaves the saved pair as it is. `cargo xtask deploy --rollback` restores the previous build saved on the Pi the
same way.

Tests: `cargo test --workspace` on macOS, and on arm64 Linux in Docker (`target/web` must
exist; libturbojpeg from `libturbojpeg0-dev`):
`docker run --rm --platform linux/arm64 -v "$PWD":/w -w /w -e CARGO_TARGET_DIR=/tmp/target
rust:1-bookworm sh -c 'apt-get update -qq && apt-get install -y -qq libturbojpeg0-dev &&
cargo test --workspace --locked'`.
