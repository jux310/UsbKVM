//! In-memory implementations of the backend traits, for the tests (`--replay` uses the fake
//! HID and USB state with the real pipeline).
//!
//! The fake screen is a real RGB565 frame with an update count and change history, the fake
//! video encodes real JPEGs (libjpeg-turbo) and serves the real rect stream wire format, and the
//! fake HID device records every report and draws the absolute pointer on the fake screen,
//! so the web UI and the agent API behave end to end.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use bytes::{BufMut, Bytes, BytesMut};
use futures_util::stream;
use tokio::sync::{oneshot, watch};

use crate::backend::*;
use crate::settings::EncoderSettings;

const HISTORY: usize = 64;

struct ScreenInner {
    width: u32,
    height: u32,
    pixels: Vec<u16>,
    seq: u32,
    /// (seq, when, changed rect) of the last updates.
    history: VecDeque<(u32, Instant, Rect)>,
}

/// A published RGB565 frame (stand-in for `video::FrameStore`).
pub struct FakeScreen {
    inner: Mutex<ScreenInner>,
    updates: watch::Sender<u32>,
}

impl FakeScreen {
    /// A black screen; creating it counts as the first update.
    pub fn new(width: u32, height: u32) -> Self {
        let screen = Self {
            inner: Mutex::new(ScreenInner { width, height, pixels: vec![0; (width * height) as usize], seq: 0, history: VecDeque::with_capacity(HISTORY) }),
            updates: watch::channel(0).0,
        };
        screen.resize(width, height);
        screen
    }

    /// Changes the size, clears the screen and publishes a full update.
    pub fn resize(&self, width: u32, height: u32) {
        let mut inner = self.inner.lock().unwrap();
        inner.width = width;
        inner.height = height;
        inner.pixels = vec![0; (width * height) as usize];
        let rect = Rect { x: 0, y: 0, width, height };
        Self::record(&mut inner, rect);
        let seq = inner.seq;
        drop(inner);
        self.updates.send_replace(seq);
    }

    /// Lets `f` draw into the frame; it returns the rect it changed (None: nothing changed).
    pub fn update(&self, f: impl FnOnce(&mut [u16], u32, u32) -> Option<Rect>) {
        let mut inner = self.inner.lock().unwrap();
        let (w, h) = (inner.width, inner.height);
        let Some(rect) = f(&mut inner.pixels, w, h) else {
            return;
        };
        Self::record(&mut inner, rect);
        let seq = inner.seq;
        drop(inner);
        self.updates.send_replace(seq);
    }

    /// Fills a rect (clipped to the screen) with an RGB565 color.
    pub fn fill(&self, rect: Rect, color: u16) {
        self.update(|pixels, w, h| {
            let x2 = (rect.x + rect.width).min(w);
            let y2 = (rect.y + rect.height).min(h);
            if rect.x >= x2 || rect.y >= y2 {
                return None;
            }
            for y in rect.y..y2 {
                pixels[(y * w + rect.x) as usize..(y * w + x2) as usize].fill(color);
            }
            Some(Rect { x: rect.x, y: rect.y, width: x2 - rect.x, height: y2 - rect.y })
        });
    }

    fn record(inner: &mut ScreenInner, rect: Rect) {
        inner.seq = inner.seq.wrapping_add(1);
        if inner.history.len() == HISTORY {
            inner.history.pop_front();
        }
        let seq = inner.seq;
        inner.history.push_back((seq, Instant::now(), rect));
    }
}

fn intersects(a: Rect, b: Rect) -> bool {
    a.x < b.x + b.width && b.x < a.x + a.width && a.y < b.y + b.height && b.y < a.y + a.height
}

impl Screen for FakeScreen {
    fn size(&self) -> (u32, u32) {
        let inner = self.inner.lock().unwrap();
        (inner.width, inner.height)
    }

    fn seq(&self) -> u32 {
        self.inner.lock().unwrap().seq
    }

    fn with_frame(&self, f: &mut FrameVisitor<'_>) {
        let inner = self.inner.lock().unwrap();
        f(&inner.pixels, inner.width, inner.height, inner.seq);
    }

    fn change_since(&self, since: u32, region: Option<Rect>) -> Change {
        let inner = self.inner.lock().unwrap();
        let current = inner.seq;
        let pending = current.wrapping_sub(since) as i32;
        let mut change = Change { seq: current, changed: false, last_change: Instant::now() };
        if pending <= 0 {
            return change;
        }
        let available = (pending as usize).min(inner.history.len());
        for (_, when, rect) in inner.history.iter().rev().take(available) {
            if region.is_none_or(|r| intersects(r, *rect)) {
                change.changed = true;
                change.last_change = *when;
                return change;
            }
        }
        if pending as usize > inner.history.len() {
            change.changed = true;
            change.last_change = inner.history.front().map_or(Instant::now(), |h| h.1);
        }
        change
    }

    fn changed_rects_since(&self, since: u32) -> Option<Vec<Rect>> {
        let inner = self.inner.lock().unwrap();
        let pending = inner.seq.wrapping_sub(since) as i32;
        if pending <= 0 {
            return Some(Vec::new());
        }
        if pending as usize > inner.history.len() {
            return None;
        }
        let mut rects: Vec<Rect> = Vec::new();
        for (_, _, rect) in inner.history.iter().rev().take(pending as usize) {
            if !rects.contains(rect) {
                rects.push(*rect);
            }
        }
        Some(rects)
    }

    fn wait_for_update(&self) -> BoxFuture<()> {
        let mut rx = self.updates.subscribe();
        Box::pin(async move {
            let _ = rx.changed().await;
        })
    }

    fn flush(&self) -> BoxFuture<()> {
        Box::pin(async {})
    }
}

/// JPEG from RGBX pixels with libjpeg-turbo; empty on failure (as the real pipeline).
pub fn encode_jpeg(rgbx: &[u8], width: u32, height: u32, quality: u8, subsampling: video::Subsampling) -> Vec<u8> {
    let (w, h) = (width as usize, height as usize);
    let mut out = Vec::new();
    let result = video::jpeg::Compressor::new(quality as i32, subsampling).and_then(|mut c| c.compress_rgbx(rgbx, w, w * 4, h, &mut out, None));
    if let Err(e) = result {
        crate::logger::error_with("JPEG encode failed", &e);
        out.clear();
    }
    out
}

/// Whole-frame JPEG encoder (stand-in for the frame publisher and the VideoCore).
pub struct FakeFrameEncoder {
    settings: EncoderSettings,
}

impl FakeFrameEncoder {
    fn encode(&mut self, pixels: &[u16], width: u32, height: u32) -> Vec<u8> {
        let mut rgbx = vec![0; (width * height) as usize * 4];
        video::yuv::rgb565_row_to_rgbx(&pixels[..(width * height) as usize], &mut rgbx);
        encode_jpeg(&rgbx, width, height, self.settings.quality, self.settings.subsampling)
    }
}

/// Counters the fake video fills, so `--statistics` prints something in replay mode.
#[derive(Default)]
pub struct FakeStats {
    pub video_frames: AtomicU64,
    pub video_encode_ns: AtomicU64,
    pub video_rects: AtomicU64,
    pub video_bytes: AtomicU64,
    pub transfers: AtomicU64,
    pub received: AtomicU64,
    pub process_ns: AtomicU64,
    pub frames_copied: AtomicU64,
}

impl StatisticsSource for FakeStats {
    fn snapshot(&self) -> Statistics {
        Statistics {
            dl_total_received: self.received.load(Ordering::Relaxed),
            dl_total_transfers: self.transfers.load(Ordering::Relaxed),
            dl_total_process_time: self.process_ns.load(Ordering::Relaxed),
            total_frames_copied: self.frames_copied.load(Ordering::Relaxed),
            total_video_frames_encoded: self.video_frames.load(Ordering::Relaxed),
            total_video_frames_encode_time: self.video_encode_ns.load(Ordering::Relaxed),
            total_video_rects: self.video_rects.load(Ordering::Relaxed),
            total_video_bytes: self.video_bytes.load(Ordering::Relaxed),
            ..Default::default()
        }
    }
}

/// Encoders and the rect stream over a [`Screen`]; no H.264 (the viewer falls back to JPEG).
pub struct FakeVideo {
    screen: Arc<dyn Screen>,
    stats: Arc<FakeStats>,
    /// Access units sent with [`FakeVideo::send_h264`], once H.264 is turned on.
    h264: Mutex<Option<tokio::sync::broadcast::Sender<Bytes>>>,
}

impl FakeVideo {
    pub fn new(screen: Arc<dyn Screen>, stats: Arc<FakeStats>) -> Self {
        Self { screen, stats, h264: Mutex::new(None) }
    }

    /// Makes H.264 available, as with the hardware encoder.
    pub fn enable_h264(&self) {
        *self.h264.lock().unwrap() = Some(tokio::sync::broadcast::channel(16).0);
    }

    /// Sends one access unit to the H.264 subscribers; returns how many there are.
    pub fn send_h264(&self, access_unit: &[u8]) -> usize {
        let Some(tx) = self.h264.lock().unwrap().clone() else { return 0 };
        tx.send(Bytes::copy_from_slice(access_unit)).unwrap_or(0)
    }
}

/// One rect packet: 12-byte header and the JPEG.
pub fn rect_packet(screen_width: u32, screen_height: u32, x: u32, y: u32, jpeg: &[u8]) -> Bytes {
    let mut b = BytesMut::with_capacity(12 + jpeg.len());
    b.put_u16_le(screen_width as u16);
    b.put_u16_le(screen_height as u16);
    b.put_u16_le(x as u16);
    b.put_u16_le(y as u16);
    b.put_u32_le(jpeg.len() as u32);
    b.put_slice(jpeg);
    b.freeze()
}

impl Video for FakeVideo {
    fn encode_rgbx_jpeg(&self, rgbx: &[u8], width: u32, height: u32, quality: u8) -> Vec<u8> {
        encode_jpeg(rgbx, width, height, quality, video::Subsampling::S444)
    }

    fn subscribe_rects(&self, settings: EncoderSettings) -> Option<PacketStream> {
        let screen = self.screen.clone();
        let stats = self.stats.clone();
        Some(Box::pin(stream::unfold(None::<BoxFuture<()>>, move |waiter| {
            let screen = screen.clone();
            let stats = stats.clone();
            async move {
                if let Some(waiter) = waiter {
                    waiter.await;
                }
                // Take the next waiter before copying, so a change during the encode is not missed.
                let next = screen.wait_for_update();
                let mut frame = (Vec::new(), 0, 0);
                screen.with_frame(&mut |pixels, w, h, _| frame = (pixels.to_vec(), w, h));
                let (pixels, w, h) = frame;
                let start = Instant::now();
                let jpeg = tokio::task::spawn_blocking(move || FakeFrameEncoder { settings }.encode(&pixels, w, h)).await.ok()?;
                stats.video_frames.fetch_add(1, Ordering::Relaxed);
                stats.video_encode_ns.fetch_add(start.elapsed().as_nanos() as u64, Ordering::Relaxed);
                stats.video_rects.fetch_add(1, Ordering::Relaxed);
                stats.video_bytes.fetch_add(jpeg.len() as u64 + 12, Ordering::Relaxed);
                Some((rect_packet(w, h, 0, 0, &jpeg), Some(next)))
            }
        })))
    }

    fn h264_available(&self) -> bool {
        self.h264.lock().unwrap().is_some()
    }

    fn subscribe_h264(&self) -> PacketStream {
        match self.h264.lock().unwrap().as_ref() {
            Some(tx) => Box::pin(stream::unfold(tx.subscribe(), |mut rx| async move {
                loop {
                    match rx.recv().await {
                        Ok(record) => return Some((record, rx)),
                        Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                        Err(_) => return None,
                    }
                }
            })),
            None => Box::pin(stream::empty()),
        }
    }

    fn request_h264_keyframe(&self) {}
}

type Reports = Arc<Mutex<Vec<(HidFunction, Vec<u8>)>>>;

/// Records the reports written to each HID function. With a screen attached it draws the
/// absolute pointer as a small square, so input has a visible effect.
pub struct FakeHid {
    present: AtomicBool,
    absolute: AtomicBool,
    reports: Reports,
    screen: Option<Arc<FakeScreen>>,
    fail_writes: AtomicBool,
    time_out_writes: AtomicBool,
    shut_down: AtomicBool,
    /// The functions whose device node was found before (`UsbHid` keeps their paths).
    known: Mutex<Vec<HidFunction>>,
    held_write: HeldWrite,
    /// Mouse function switches (each one a re-plug on a real gadget).
    switches: std::sync::atomic::AtomicU32,
}

impl Default for FakeHid {
    fn default() -> Self {
        Self::new()
    }
}

impl FakeHid {
    pub fn new() -> Self {
        Self {
            present: AtomicBool::new(true),
            absolute: AtomicBool::new(true),
            reports: Arc::default(),
            screen: None,
            fail_writes: AtomicBool::new(false),
            time_out_writes: AtomicBool::new(false),
            shut_down: AtomicBool::new(false),
            known: Mutex::default(),
            held_write: Arc::default(),
            switches: std::sync::atomic::AtomicU32::new(0),
        }
    }

    /// How many times the mouse function was switched (a re-plug on a real gadget).
    pub fn switches(&self) -> u32 {
        self.switches.load(Ordering::SeqCst)
    }

    pub fn with_screen(screen: Arc<FakeScreen>) -> Self {
        Self { screen: Some(screen), ..Self::new() }
    }

    /// Whether the device nodes exist. Without them `open` returns `Ok(None)`, but the first
    /// one of a function opened before fails: only then is its known path given up.
    pub fn set_present(&self, present: bool) {
        self.present.store(present, Ordering::SeqCst);
    }

    /// Makes writes fail with EIO (host not reading).
    pub fn set_fail_writes(&self, fail: bool) {
        self.fail_writes.store(fail, Ordering::SeqCst);
    }

    /// Makes writes time out (a suspended host takes no reports).
    pub fn set_time_out_writes(&self, time_out: bool) {
        self.time_out_writes.store(time_out, Ordering::SeqCst);
    }

    /// Makes writes fail with ESHUTDOWN (the host reset the bus or is gone).
    pub fn set_shut_down(&self, shut_down: bool) {
        self.shut_down.store(shut_down, Ordering::SeqCst);
    }

    /// Makes the next write wait, as for a host that has not read the report before it, until
    /// the sender returned is used or dropped. The receiver tells when it waits.
    pub fn hold_next_write(&self) -> (oneshot::Receiver<()>, oneshot::Sender<()>) {
        let (waits_tx, waits) = oneshot::channel();
        let (go, go_rx) = oneshot::channel();
        *self.held_write.lock().unwrap() = Some((waits_tx, go_rx));
        (waits, go)
    }

    /// Selects the active mouse function without writing a report.
    pub fn set_absolute_active(&self, active: bool) {
        self.absolute.store(active, Ordering::SeqCst);
    }

    /// Removes and returns the reports written to `function`.
    pub fn take(&self, function: HidFunction) -> Vec<Vec<u8>> {
        let mut reports = self.reports.lock().unwrap();
        let (taken, kept): (Vec<_>, Vec<_>) = reports.drain(..).partition(|(f, _)| *f == function);
        *reports = kept;
        taken.into_iter().map(|(_, r)| r).collect()
    }
}

/// See [`FakeHid::hold_next_write`].
type HeldWrite = Arc<Mutex<Option<(oneshot::Sender<()>, oneshot::Receiver<()>)>>>;

struct FakeHidWriter {
    function: HidFunction,
    reports: Reports,
    screen: Option<Arc<FakeScreen>>,
    fail: bool,
    time_out: bool,
    shut_down: bool,
    held_write: HeldWrite,
}

impl HidWriter for FakeHidWriter {
    fn write_report(&mut self, report: &[u8]) -> std::io::Result<()> {
        let held = self.held_write.lock().unwrap().take();
        if let Some((waits, go)) = held {
            let _ = waits.send(());
            let _ = go.blocking_recv();
        }
        if self.fail {
            return Err(std::io::Error::from_raw_os_error(5));
        }
        if self.time_out {
            return Err(std::io::Error::new(std::io::ErrorKind::TimedOut, "the host took no HID report"));
        }
        if self.shut_down {
            return Err(std::io::Error::from_raw_os_error(libc::ESHUTDOWN));
        }
        self.reports.lock().unwrap().push((self.function, report.to_vec()));
        if let (Some(screen), HidFunction::AbsoluteMouse, [1, buttons, x0, x1, y0, y1]) = (&self.screen, self.function, report) {
            let (w, h) = screen.size();
            let x = i16::from_le_bytes([*x0, *x1]) as u64 * w as u64 / 32768;
            let y = i16::from_le_bytes([*y0, *y1]) as u64 * h as u64 / 32768;
            let color = if *buttons != 0 { 0xF800 } else { 0xFFFF };
            screen.fill(Rect { x: (x as u32).saturating_sub(2), y: (y as u32).saturating_sub(2), width: 5, height: 5 }, color);
        }
        Ok(())
    }
}

impl HidDevice for FakeHid {
    fn open(&self, function: HidFunction, may_switch: bool) -> std::io::Result<Option<Box<dyn HidWriter>>> {
        let wanted = match function {
            HidFunction::AbsoluteMouse => Some(true),
            HidFunction::BootMouse => Some(false),
            HidFunction::Keyboard => None,
        };
        if let Some(absolute) = wanted
            && self.absolute.load(Ordering::SeqCst) != absolute
        {
            if !may_switch {
                return Err(std::io::Error::new(std::io::ErrorKind::PermissionDenied, "switching the mouse function re-plugs the USB device"));
            }
            self.absolute.store(absolute, Ordering::SeqCst);
            self.switches.fetch_add(1, Ordering::SeqCst);
        }
        let mut known = self.known.lock().unwrap();
        if !self.present.load(Ordering::SeqCst) {
            let Some(i) = known.iter().position(|f| *f == function) else { return Ok(None) };
            known.remove(i);
            return Err(std::io::Error::from_raw_os_error(libc::ENOENT));
        }
        if !known.contains(&function) {
            known.push(function);
        }
        Ok(Some(Box::new(FakeHidWriter {
            function,
            reports: self.reports.clone(),
            screen: self.screen.clone(),
            fail: self.fail_writes.load(Ordering::SeqCst),
            time_out: self.time_out_writes.load(Ordering::SeqCst),
            shut_down: self.shut_down.load(Ordering::SeqCst),
            held_write: self.held_write.clone(),
        })))
    }

    fn absolute_mouse_active(&self) -> bool {
        self.absolute.load(Ordering::SeqCst)
    }
}

/// A UDC that changes state immediately.
pub struct FakeUsb {
    state: Mutex<UdcState>,
    bound: AtomicBool,
    display: AtomicBool,
    driver: Mutex<HostDriver>,
    pub calls: Mutex<Vec<String>>,
}

impl FakeUsb {
    pub fn configured() -> Self {
        Self {
            state: Mutex::new(UdcState::Configured),
            bound: AtomicBool::new(true),
            display: AtomicBool::new(true),
            driver: Mutex::default(),
            calls: Mutex::default(),
        }
    }

    pub fn unbound() -> Self {
        Self {
            state: Mutex::new(UdcState::NotAttached),
            bound: AtomicBool::new(false),
            display: AtomicBool::new(false),
            driver: Mutex::default(),
            calls: Mutex::default(),
        }
    }

    pub fn set_state(&self, state: UdcState) {
        *self.state.lock().unwrap() = state;
    }

    pub fn set_display_enabled(&self, enabled: bool) {
        self.display.store(enabled, Ordering::SeqCst);
    }

    pub fn set_host_driver(&self, driver: HostDriver) {
        *self.driver.lock().unwrap() = driver;
    }
}

impl Usb for FakeUsb {
    fn udc_state(&self) -> std::io::Result<UdcState> {
        Ok(*self.state.lock().unwrap())
    }

    fn gadget_bound(&self) -> std::io::Result<bool> {
        Ok(self.bound.load(Ordering::SeqCst))
    }

    fn bind(&self) -> std::io::Result<()> {
        self.calls.lock().unwrap().push("bind".into());
        self.bound.store(true, Ordering::SeqCst);
        self.set_state(UdcState::Configured);
        self.display.store(true, Ordering::SeqCst);
        Ok(())
    }

    fn soft_connect(&self, connect: bool) -> std::io::Result<()> {
        self.calls.lock().unwrap().push(if connect { "connect" } else { "disconnect" }.into());
        self.set_state(if connect { UdcState::Configured } else { UdcState::NotAttached });
        self.display.store(connect, Ordering::SeqCst);
        Ok(())
    }

    fn display_enabled(&self) -> bool {
        self.display.load(Ordering::SeqCst)
    }

    fn host_driver(&self) -> HostDriver {
        *self.driver.lock().unwrap()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn change_history() {
        let s = FakeScreen::new(100, 100);
        let start = s.seq();
        assert_eq!(start, 1);
        assert!(!s.change_since(start, None).changed);
        s.fill(Rect { x: 0, y: 0, width: 10, height: 10 }, 0xFFFF);
        assert!(s.change_since(start, None).changed);
        assert!(!s.change_since(start, Some(Rect { x: 50, y: 50, width: 10, height: 10 })).changed);
        assert!(s.change_since(start, Some(Rect { x: 5, y: 5, width: 10, height: 10 })).changed);
        // Older than the history counts as changed.
        for _ in 0..70 {
            s.fill(Rect { x: 0, y: 0, width: 1, height: 1 }, 1);
        }
        assert!(s.change_since(start, Some(Rect { x: 50, y: 50, width: 10, height: 10 })).changed);
    }
}
