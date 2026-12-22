//! What the server needs from the other crates (`video`, `usbg`, `displaylink`).
//!
//! Every trait here is small on purpose: `crate::pipeline` (screen, video, statistics) and
//! `crate::usb` (gadget, HID, UDC) implement them on the real crates (see "usbkvm" in
//! `ARCHITECTURE.md`); `crate::fake` implements them in memory for the tests.

use std::future::Future;
use std::io;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;

use bytes::Bytes;
use futures_util::Stream;

use crate::settings::EncoderSettings;

pub type BoxFuture<T> = Pin<Box<dyn Future<Output = T> + Send + 'static>>;

/// A stream of encoded packets, already in their wire format (rect packets with their
/// 12-byte header, or H.264 frames with theirs). The stream ends when the source stops.
pub type PacketStream = Pin<Box<dyn Stream<Item = Bytes> + Send + 'static>>;

/// Receives `(pixels, width, height, seq)` of the published frame, see [`Screen::with_frame`].
pub type FrameVisitor<'a> = dyn FnMut(&[u16], u32, u32, u32) + 'a;

/// A rectangle in screen pixels.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Rect {
    pub x: u32,
    pub y: u32,
    pub width: u32,
    pub height: u32,
}

/// Result of [`Screen::change_since`].
#[derive(Clone, Copy, Debug)]
pub struct Change {
    /// The update count now.
    pub seq: u32,
    /// Whether a matching update exists after `since`.
    pub changed: bool,
    /// When the newest matching update was published (meaningful when `changed`).
    pub last_change: Instant,
}

/// The published screen and its publisher: implemented by `video::FrameStore`.
pub trait Screen: Send + Sync + 'static {
    /// Current width and height of the published frame.
    fn size(&self) -> (u32, u32);

    /// Update count, incremented on every published change.
    fn seq(&self) -> u32;

    /// Calls `f(pixels, width, height, seq)` with the published frame (RGB565 little-endian,
    /// stride = width) while holding the frame lock, so the pixels, size and seq agree.
    fn with_frame(&self, f: &mut FrameVisitor<'_>);

    /// Whether an update after `since` touched `region` (tile granularity is fine; updates
    /// older than the history count as matching).
    fn change_since(&self, since: u32, region: Option<Rect>) -> Change;

    /// Rectangles covering what the updates after `since` changed (tile granularity), or
    /// `None` when some of those updates are older than the history. Empty: no change.
    fn changed_rects_since(&self, since: u32) -> Option<Vec<Rect>>;

    /// Completes at the first change published after this call. Calling it also tells the
    /// publisher that someone wants the next frame.
    fn wait_for_update(&self) -> BoxFuture<()>;

    /// Completes once everything the decoder has received is published. The caller bounds
    /// the wait to 500 ms.
    fn flush(&self) -> BoxFuture<()>;
}

/// Encoders and shared streams (JPEG rectangles, H.264): implemented by the `video` crate.
pub trait Video: Send + Sync + 'static {
    /// JPEG of RGBX pixels (4 bytes per pixel, R first) at 4:4:4, for the agent screenshots.
    fn encode_rgbx_jpeg(&self, rgbx: &[u8], width: u32, height: u32, quality: u8) -> Vec<u8>;

    /// Subscribes to the `image/mjpeg+rects` stream for `settings`: packets of a 12-byte
    /// little-endian header (screen width, screen height, rect x, rect y as u16, image length
    /// as u32) and the JPEG. The first packet holds the whole screen.
    fn subscribe_rects(&self, settings: EncoderSettings) -> Option<PacketStream>;

    /// Whether the hardware H.264 encoder exists.
    fn h264_available(&self) -> bool;

    /// Subscribes to the `video/h264+frames` stream: 12-byte little-endian header (width and
    /// height as u16, flags as u32 with bit 0 = keyframe, access unit length as u32) and one
    /// Annex B access unit. The first frame a subscriber gets is an IDR.
    fn subscribe_h264(&self) -> PacketStream;

    /// The next H.264 frame is an IDR for every viewer.
    fn request_h264_keyframe(&self);
}

/// The HID functions of the gadget.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HidFunction {
    /// `bkb`: boot keyboard, 8-byte reports.
    Keyboard,
    /// `bms`: boot mouse, 4-byte reports (buttons, x, y, wheel).
    BootMouse,
    /// `cms`: composite absolute mouse, report 1 (id, buttons, x, y as i16 LE: 6 bytes)
    /// and report 2 (id, wheel: 2 bytes).
    AbsoluteMouse,
}

/// An open HID device node (`/dev/hidgN`) for one batch of reports.
pub trait HidWriter: Send + 'static {
    /// Writes one report. Blocking; the server calls it off the async threads.
    fn write_report(&mut self, report: &[u8]) -> io::Result<()>;
}

/// The HID gadget functions: implemented by `usbg`.
pub trait HidDevice: Send + Sync + 'static {
    /// Opens the device node of `function` for one batch. For a mouse function that is not
    /// the one exposed to the host it first switches to it (which unbinds and rebinds the UDC:
    /// the host sees a re-plug) when `may_switch`, and otherwise fails with
    /// [`io::ErrorKind::PermissionDenied`] without touching the gadget; the check and the
    /// switch happen under one lock. `Ok(None)`: the device node does not exist (the gadget
    /// is not bound). After an error the next call looks the device node up again.
    /// Blocking; the server calls it off the async threads.
    fn open(&self, function: HidFunction, may_switch: bool) -> io::Result<Option<Box<dyn HidWriter>>>;

    /// True when the absolute mouse (`cms`) is the mouse function exposed to the host.
    fn absolute_mouse_active(&self) -> bool;
}

/// `/sys/class/udc/<udc>/state`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UdcState {
    Unknown,
    NotAttached,
    Attached,
    Powered,
    Reconnecting,
    Unauthenticated,
    Default,
    Address,
    Configured,
    Suspended,
}

impl UdcState {
    /// Parses what the sysfs `state` file says.
    pub fn parse(value: &str) -> Self {
        match value {
            "not attached" => Self::NotAttached,
            "attached" => Self::Attached,
            "powered" => Self::Powered,
            "reconnecting" => Self::Reconnecting,
            "unauthenticated" => Self::Unauthenticated,
            "default" => Self::Default,
            "address" => Self::Address,
            "configured" => Self::Configured,
            "suspended" => Self::Suspended,
            _ => Self::Unknown,
        }
    }

    /// Attached or configured: the host sees the device.
    pub fn is_attached(self) -> bool {
        matches!(self, Self::Attached | Self::Configured)
    }

    /// The state name in lower case without separators, as the agent API reports it
    /// (`notattached`, `configured`).
    pub fn name(self) -> &'static str {
        match self {
            Self::Unknown => "unknown",
            Self::NotAttached => "notattached",
            Self::Attached => "attached",
            Self::Powered => "powered",
            Self::Reconnecting => "reconnecting",
            Self::Unauthenticated => "unauthenticated",
            Self::Default => "default",
            Self::Address => "address",
            Self::Configured => "configured",
            Self::Suspended => "suspended",
        }
    }
}

/// The UDC and the DisplayLink function state: implemented by `usbg`.
pub trait Usb: Send + Sync + 'static {
    /// The UDC's state from `/sys/class/udc/<udc>/state`.
    fn udc_state(&self) -> io::Result<UdcState>;

    /// Whether the gadget's `UDC` file names a UDC (is not empty).
    fn gadget_bound(&self) -> io::Result<bool>;

    /// Binds the gadget to the UDC (writes its name to the gadget's `UDC` file).
    fn bind(&self) -> io::Result<()>;

    /// Writes `connect` or `disconnect` to the UDC's `soft_connect`. A disconnect is noted
    /// until the next connect or bind, so `usbkvm-recover` does not take it for a wedged
    /// controller.
    fn soft_connect(&self, connect: bool) -> io::Result<()>;

    /// True while the host has the DisplayLink function enabled.
    fn display_enabled(&self) -> bool;

    /// What the host's DisplayLink driver showed of itself since the host last bound the
    /// function (nothing after a restart in place, until the host binds it again).
    fn host_driver(&self) -> HostDriver {
        HostDriver::default()
    }
}

/// Traits of the host's DisplayLink driver, from its control requests.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct HostDriver {
    /// `wIndex` of its EDID reads (vendor request 0x02): 0xa1 from Linux's `udl` and `udlfb`.
    pub edid_index: Option<u16>,
    /// Which of `displaylink::vendor::KNOWN_ENCRYPTION_KEYS` it set (request 0x12), from 1.
    pub key: Option<u8>,
}

impl HostDriver {
    /// DisplayLink's own driver, the one Windows installs: it reads the EDID at index 0x10a1
    /// or sets the second key, which Linux's open drivers never do.
    pub fn is_windows(&self) -> bool {
        self.edid_index == Some(0x10a1) || self.key == Some(2)
    }
}

/// Counters for the statistics line. Times are nanoseconds; each crate fills the ones it
/// owns.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Statistics {
    pub dl_total_received: u64,
    pub dl_total_io_time: u64,
    pub dl_total_process_time: u64,
    pub dl_total_transfers: u64,
    /// Decoder waiting at a frame sync for the publisher (inside `dl_total_process_time`).
    pub dl_total_stall_time: u64,
    /// Parallel decoder workers, summed over workers.
    pub dl_total_worker_time: u64,
    /// USB receive loop handing transfers to the parallel decoder, waits included.
    pub dl_total_submit_time: u64,
    /// Parallel decoder: transfers not decoded ahead.
    pub dl_total_sequential_transfers: u64,
    pub total_frames_copied: u64,
    /// Publisher diffs of the whole screen.
    pub total_full_diffs: u64,
    pub total_frame_copy_time: u64,
    /// Publisher waiting for a frame sync.
    pub total_publish_wait_time: u64,
    pub total_sync_publishes: u64,
    pub total_sync_timeouts: u64,
    /// Once per frame and JPEG settings, shared by the viewers.
    pub total_video_frames_encoded: u64,
    pub total_video_frames_encode_time: u64,
    pub total_video_rects: u64,
    pub total_video_bytes: u64,
    /// Transfer decoded until its JPEG is ready to send.
    pub total_video_latency: u64,
    pub total_video_latency_samples: u64,
    pub total_h264_frames: u64,
    pub total_h264_key_frames: u64,
    pub total_h264_encode_time: u64,
    pub total_h264_prepare_time: u64,
    pub total_h264_bytes: u64,
    pub total_h264_latency: u64,
    pub total_h264_latency_samples: u64,
}

/// Source of the statistics counters (decoder, publisher, hubs).
pub trait StatisticsSource: Send + Sync + 'static {
    fn snapshot(&self) -> Statistics;
}

/// Cooperative stop signal shared by the server and the gadget loops.
#[derive(Clone, Default)]
pub struct StopToken(Arc<AtomicBool>);

impl StopToken {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn stop(&self) {
        self.0.store(true, Ordering::SeqCst);
    }

    pub fn is_stopped(&self) -> bool {
        self.0.load(Ordering::SeqCst)
    }
}

/// The two loops of a started gadget. `receive` runs on its own thread: if it returns an
/// error the process exits (fail-fast, so the host never sees an attached device nobody
/// reads). `control` runs on the main thread and returns when the function was closed or
/// the stop token is set.
pub struct GadgetLoops {
    pub receive: Box<dyn FnOnce(StopToken) -> anyhow::Result<()> + Send>,
    pub control: Box<dyn FnOnce(StopToken) -> anyhow::Result<()> + Send>,
}

/// The USB gadget lifecycle (gadget setup, then the DisplayLink receive loop): `usbg` +
/// `displaylink` + the `video` publisher.
pub trait Gadget: Send + 'static {
    /// Creates or updates the ConfigFS gadget (device ids, strings, config `c.1` with the
    /// `dl`, `bkb` and `cms` functions; `bms` created but not linked) and mounts FunctionFS.
    /// Called once the HTTP listeners are bound.
    fn configure(&mut self) -> anyhow::Result<()>;

    /// Opens the FunctionFS function (descriptors, EDID, vendor requests), queues the bulk
    /// reads and returns the loops. The gadget reports to the server through `hooks`:
    /// FunctionFS state changes (with the UDC state read then), keyboard LED reports read
    /// from the keyboard function, and each bulk transfer for `USBKVM_DL_RECORD`.
    fn start(&mut self, hooks: crate::app::Hooks) -> anyhow::Result<GadgetLoops>;
}

/// Feeds one recorded or received bulk transfer to the decoder (replay source).
pub trait TransferSink: Send + 'static {
    fn process(&mut self, transfer: &[u8]);

    /// Waits until every transfer given to [`TransferSink::process`] has been applied.
    fn flush(&mut self) {}

    /// Called at the end of each pass over a recording, once everything was submitted;
    /// returns a line to print (the real decoder reports its framebuffer hash).
    fn pass_done(&mut self) -> Option<String> {
        None
    }
}

/// Everything the server runs on.
pub struct Platform {
    pub screen: Arc<dyn Screen>,
    pub video: Arc<dyn Video>,
    pub hid: Arc<dyn HidDevice>,
    pub usb: Arc<dyn Usb>,
    pub stats: Arc<dyn StatisticsSource>,
    pub gadget: Box<dyn Gadget>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn udc_states() {
        assert_eq!(UdcState::parse("configured"), UdcState::Configured);
        assert_eq!(UdcState::parse("not attached"), UdcState::NotAttached);
        assert_eq!(UdcState::parse("suspended"), UdcState::Suspended);
        assert_eq!(UdcState::parse("weird"), UdcState::Unknown);
        assert!(UdcState::Configured.is_attached() && UdcState::Attached.is_attached());
        assert!(!UdcState::Suspended.is_attached() && !UdcState::Powered.is_attached());
    }
}
