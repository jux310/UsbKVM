//! The H.264 screen stream for the web UI ("video/h264+frames") on the VideoCore
//! encoder.
//!
//! One encoder serves every H.264 viewer: each change is encoded once (whole frames,
//! Constrained Baseline, no B-frames, SPS/PPS in front of every IDR, VBR) and the same
//! access unit goes to all of them. Frames are encoded when the screen changed and a
//! viewer can take one, so the frame rate follows the screen and the slowest link only
//! slows itself, and once a second while it stays still: browsers ask for a keyframe after
//! 3 s without a frame, and the unchanged screen is a P-frame of a few hundred bytes. While
//! the VideoCore encodes a frame, the publisher is already asked for the next one.
//!
//! Wire format, repeated: a 12-byte little-endian header (screen width and height as
//! u16, flags as u32 with bit 0 = keyframe, then the access unit length as u32) followed
//! by one Annex B access unit ([`crate::wire::h264_header`]).
//!
//! A joining viewer, a decode error in a browser and a viewer whose queue overflowed
//! (4 frames) cause a forced IDR, at most one per second. Until then the viewers that joined
//! or overflowed get nothing, since a P-frame without its references is useless; after a
//! decode error the P-frames go on, since the other viewers can use them.

use crate::stats::{self, Counter};
use crate::store::FrameStore;
use crate::sync::{Signal, block_on_timeout, lock};
use crate::tiles::DirtyTiles;
use crate::v4l2::{DEFAULT_DEVICE, V4l2Encoder, V4l2Options};
use crate::wire::{H264_HEADER_SIZE, h264_header};
use std::collections::VecDeque;
use std::future::{Future, poll_fn};
use std::io;
use std::ops::Deref;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::task::{Poll, Waker};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

// Frames a viewer may have queued (encoded, not yet written to its connection).
const MAX_QUEUED_FRAMES: usize = 4;

// Forced IDRs (joins, requests, overflows) are spaced at least this far apart: at 1080p
// an IDR is 100-700 kB, and a viewer that keeps overflowing would make every viewer pay.
const MIN_KEY_FRAME_INTERVAL: Duration = Duration::from_secs(1);

// Longest time without a frame while viewers are connected.
const IDLE_FRAME_INTERVAL: Duration = Duration::from_secs(1);

/// Encoder settings of the H.264 stream.
#[derive(Clone, Debug)]
pub struct H264Options {
    /// Bit/s of the rate control (VBR), `--h264-bitrate`.
    pub bitrate: u32,
    /// Frame rate the rate control assumes, `--h264-fps`.
    pub fps: u32,
    pub device: String,
}

impl Default for H264Options {
    fn default() -> Self {
        H264Options { bitrate: 6_000_000, fps: 30, device: DEFAULT_DEVICE.into() }
    }
}

/// The H.264 stream of one frame store. Cheap to clone.
#[derive(Clone)]
pub struct H264Hub {
    inner: Arc<Inner>,
}

struct Inner {
    store: Arc<FrameStore>,
    options: H264Options,
    available: OnceLock<bool>,
    wake: Arc<Signal>,
    state: Mutex<State>,
}

struct State {
    subscribers: Vec<Subscriber>,
    next_id: u64,
    // Stop flag of the running encode thread.
    running: Option<Arc<AtomicBool>>,
    thread: Option<JoinHandle<()>>,
    key_frame_requested: bool,
}

struct Subscriber {
    id: u64,
    queue: VecDeque<H264Packet>,
    waker: Option<Waker>,
    needs_key_frame: bool,
}

impl H264Hub {
    pub fn new(store: Arc<FrameStore>, options: H264Options) -> H264Hub {
        H264Hub {
            inner: Arc::new(Inner {
                store,
                options,
                available: OnceLock::new(),
                wake: Arc::new(Signal::default()),
                state: Mutex::new(State { subscribers: Vec::new(), next_id: 1, running: None, thread: None, key_frame_requested: false }),
            }),
        }
    }

    /// Whether the hardware H.264 encoder exists (probed once). Without it the HTTP layer
    /// answers 404 so the viewer falls back to the JPEG rects.
    pub fn is_available(&self) -> bool {
        *self.inner.available.get_or_init(|| V4l2Encoder::is_available(&self.inner.options.device))
    }

    /// Adds a viewer; starts the encoder with the first one. Its first frame is an IDR.
    pub fn subscribe(&self) -> H264Subscription {
        let inner = &self.inner;
        let id = {
            let mut state = lock(&inner.state);
            let id = state.next_id;
            state.next_id += 1;
            state.subscribers.push(Subscriber { id, queue: VecDeque::new(), waker: None, needs_key_frame: true });
            if state.running.is_none() {
                let stop = Arc::new(AtomicBool::new(false));
                state.running = Some(stop.clone());
                let previous = state.thread.take();
                let thread_inner = inner.clone();
                state.thread = Some(
                    std::thread::Builder::new().name("h264 stream".into()).spawn(move || run(thread_inner, stop, previous)).expect("spawn the H.264 thread"),
                );
            }
            id
        };
        inner.wake.set();
        H264Subscription { hub: inner.clone(), id }
    }

    /// Asks for an IDR for every viewer (after a decode error in a browser).
    pub fn request_key_frame(&self) {
        self.inner.request_key_frame();
    }

    pub fn viewers(&self) -> usize {
        lock(&self.inner.state).subscribers.len()
    }
}

impl Inner {
    fn request_key_frame(&self) {
        {
            let mut state = lock(&self.state);
            if state.subscribers.is_empty() {
                return;
            }
            state.key_frame_requested = true;
        }
        self.wake.set();
    }

    // Whether some viewer can take a frame now; whether one of those needs an IDR and
    // whether one can use a P-frame.
    fn ready_state(&self) -> Option<(bool, bool)> {
        let state = lock(&self.state);
        let mut ready = false;
        let (mut needs_key_frame, mut takes_delta) = (false, false);
        for subscriber in state.subscribers.iter().filter(|s| s.queue.len() < MAX_QUEUED_FRAMES) {
            ready = true;
            needs_key_frame |= subscriber.needs_key_frame;
            takes_delta |= !subscriber.needs_key_frame;
        }
        ready.then_some((needs_key_frame || state.key_frame_requested, takes_delta))
    }

    fn deliver(&self, packet: H264Packet) {
        let mut state = lock(&self.state);
        if packet.key_frame() {
            state.key_frame_requested = false;
        }

        for subscriber in &mut state.subscribers {
            if packet.key_frame() {
                subscriber.needs_key_frame = false;
            } else if subscriber.needs_key_frame {
                continue;
            }

            if subscriber.queue.len() >= MAX_QUEUED_FRAMES {
                // Too far behind: what it has queued still decodes, then it waits for an IDR.
                subscriber.needs_key_frame = true;
                continue;
            }

            subscriber.queue.push_back(packet.clone());
            if let Some(waker) = subscriber.waker.take() {
                waker.wake();
            }
        }
    }
}

fn run(inner: Arc<Inner>, stop: Arc<AtomicBool>, previous: Option<JoinHandle<()>>) {
    if let Some(previous) = previous {
        // The previous loop may still be closing its encoder.
        let _ = previous.join();
    }

    if let Err(e) = encode_loop(&inner, &stop) {
        log::error!("H.264 stream error: {e}");
    }

    let mut state = lock(&inner.state);
    if !stop.load(Ordering::Acquire) {
        // Failed: end the current viewers' streams (they fall back or reconnect).
        for subscriber in &mut state.subscribers {
            if let Some(waker) = subscriber.waker.take() {
                waker.wake();
            }
        }
        state.subscribers.clear();
        if state.running.as_ref().is_some_and(|r| Arc::ptr_eq(r, &stop)) {
            state.running = None;
        }
    }
}

/// Copies the screen into the encoder's RGB565 buffer (coded size = size rounded up to
/// even), repeating the last column and row for odd sizes.
fn copy_frame(pixels: &[u16], width: usize, height: usize, destination: &mut [u8], stride: usize) {
    let coded_width = (width + 1) & !1;
    let coded_height = (height + 1) & !1;
    let row_bytes = width * 2;
    let source = crate::as_le_bytes(pixels);
    for y in 0..coded_height {
        let row = &mut destination[y * stride..y * stride + coded_width * 2];
        let from = y.min(height - 1) * row_bytes;
        row[..row_bytes].copy_from_slice(&source[from..from + row_bytes]);
        if coded_width > width {
            row.copy_within(row_bytes - 2..row_bytes, row_bytes);
        }
    }
}

// Forced IDRs are spaced by MIN_KEY_FRAME_INTERVAL.
fn key_frame_due(needs_key_frame: bool, last_key_frame: Option<Instant>, now: Instant) -> bool {
    needs_key_frame && last_key_frame.is_none_or(|t| now - t >= MIN_KEY_FRAME_INTERVAL)
}

// Counts a failed begin or encode; the third in a row ends the stream. The encoder
// rebuilds its streams on the next frame, which is then an IDR.
fn encode_failed(inner: &Inner, failures: &mut u32, e: io::Error) -> io::Result<()> {
    log::error!("H.264 encode failed: {e}");
    *failures += 1;
    if *failures >= 3 {
        return Err(e);
    }
    // No viewer can use a P-frame after a lost one.
    for subscriber in &mut lock(&inner.state).subscribers {
        subscriber.needs_key_frame = true;
    }
    Ok(())
}

fn encode_loop(inner: &Inner, stop: &AtomicBool) -> io::Result<()> {
    let store = &inner.store;
    let open =
        V4l2Options { bitrate: inner.options.bitrate, fps: inner.options.fps, idr_period: 0, device: inner.options.device.clone(), ..V4l2Options::default() };
    let mut encoder = V4l2Encoder::open(&open)?;
    let wake = inner.wake.clone();
    let client = store.create_client(Some(Arc::new(move || wake.set())));

    let mut pending = DirtyTiles::new();
    let mut pending_since: Option<Instant> = None;
    let mut last_key_frame: Option<Instant> = None;
    let mut last_frame = Instant::now();
    let mut failures = 0u32;
    let mut sequence = 0u64;
    while !stop.load(Ordering::Acquire) {
        let Some((needs_key_frame, takes_delta)) = inner.ready_state() else {
            inner.wake.wait();
            continue;
        };

        let now = Instant::now();
        let key_frame_due = key_frame_due(needs_key_frame, last_key_frame, now);

        // Set up the driver buffer for the current size before taking the lock: the first
        // frame after a size change rebuilds the encoder streams (30-85 ms).
        let (width, height) = store.size();
        let layout = match encoder.begin_frame(width, height) {
            Ok(layout) => layout,
            Err(e) => {
                encode_failed(inner, &mut failures, e)?;
                continue;
            }
        };
        let (changed, size_matches, encode);
        {
            let frame = store.lock();
            let (taken, since) = client.take_updates(&frame, &mut pending);
            if let (true, Some(since)) = (taken, since)
                && pending_since.is_none_or(|p| since < p)
            {
                pending_since = Some(since);
            }

            changed = !pending.is_empty();
            size_matches = frame.width() == width && frame.height() == height;
            // A change nobody can use (all ready viewers wait for an IDR) stays pending.
            let idle_frame_due = takes_delta && now - last_frame >= IDLE_FRAME_INTERVAL;
            encode = size_matches && (((changed || idle_frame_due) && takes_delta) || key_frame_due);
            if encode {
                copy_frame(frame.pixels(), width, height, encoder.pending_frame(), layout.stride);
            }
        }

        if !size_matches {
            continue; // resized meanwhile: set up the new size
        }

        if !encode {
            // Nothing to send: wait for a change or the keyframe interval.
            store.request_update();
            // `ready_state` reports at least one ready viewer: it needs a keyframe or takes deltas.
            if needs_key_frame {
                let wait = last_key_frame.map_or(Duration::ZERO, |t| (t + MIN_KEY_FRAME_INTERVAL).saturating_duration_since(now));
                inner.wake.wait_timeout(wait.max(Duration::from_millis(1)));
            } else {
                inner.wake.wait_timeout((last_frame + IDLE_FRAME_INTERVAL).saturating_duration_since(now).max(Duration::from_millis(1)));
            }
            continue;
        }

        // The publisher diffs on demand: ask for the next frame now, so it is published
        // while the VideoCore encodes this one.
        store.request_update();
        let encode_start = Instant::now();
        let prepare_time = encode_start - now;
        let packet = match encoder.finish_frame(key_frame_due) {
            Ok((access_unit, key_frame)) => {
                failures = 0;
                sequence += 1;
                H264Packet::new(access_unit, width, height, key_frame, if changed { pending_since } else { None }, sequence)
            }
            Err(e) => {
                encode_failed(inner, &mut failures, e)?;
                continue;
            }
        };

        let encode_end = Instant::now();
        last_frame = encode_end;
        if packet.key_frame() {
            last_key_frame = Some(encode_end);
        }

        stats::add(Counter::h264_frames, 1);
        stats::add(Counter::h264_key_frames, packet.key_frame() as u64);
        stats::add_duration(Counter::h264_encode_ns, encode_end - encode_start);
        stats::add_duration(Counter::h264_prepare_ns, prepare_time);
        stats::add(Counter::h264_bytes, (packet.len() - H264_HEADER_SIZE) as u64);
        if let (true, Some(since)) = (changed, pending_since) {
            stats::add_duration(Counter::h264_latency_ns, encode_end - since);
            stats::add(Counter::h264_latency_samples, 1);
        }

        inner.deliver(packet);
        if changed {
            pending.clear();
            pending_since = None;
        }
    }

    drop(client);
    Ok(())
}

/// One H.264 viewer. Leaves on drop (the last one closes the encoder).
pub struct H264Subscription {
    hub: Arc<Inner>,
    id: u64,
}

impl H264Subscription {
    /// The next access unit with its header; `None` when the stream ended.
    pub fn next(&self) -> impl Future<Output = Option<H264Packet>> {
        poll_fn(|cx| {
            let mut state = lock(&self.hub.state);
            let Some(subscriber) = state.subscribers.iter_mut().find(|s| s.id == self.id) else {
                return Poll::Ready(None);
            };
            let Some(packet) = subscriber.queue.pop_front() else {
                subscriber.waker = Some(cx.waker().clone());
                return Poll::Pending;
            };
            drop(state);
            self.hub.wake.set(); // room for another frame
            Poll::Ready(Some(packet))
        })
    }

    /// Blocking [`next`](Self::next): `None` on timeout, `Some(None)` at the end.
    pub fn next_blocking(&self, timeout: Option<Duration>) -> Option<Option<H264Packet>> {
        block_on_timeout(self.next(), timeout)
    }
}

impl Drop for H264Subscription {
    fn drop(&mut self) {
        let mut state = lock(&self.hub.state);
        if let Some(index) = state.subscribers.iter().position(|s| s.id == self.id) {
            let mut subscriber = state.subscribers.remove(index);
            if let Some(waker) = subscriber.waker.take() {
                waker.wake();
            }
        }

        if state.subscribers.is_empty()
            && let Some(stop) = state.running.take()
        {
            // Close the encoder (and its VideoCore buffers) when nobody watches.
            stop.store(true, Ordering::Release);
            drop(state);
            self.hub.wake.set();
        }
    }
}

/// One access unit with its stream header, shared by the viewers it goes to. Cheap to
/// clone; `AsRef<[u8]>` gives the bytes to write.
#[derive(Clone)]
pub struct H264Packet(Arc<PacketInner>);

struct PacketInner {
    buffer: Vec<u8>,
    key_frame: bool,
    source_timestamp: Option<Instant>,
    sequence: u64,
}

impl H264Packet {
    /// Builds a packet (header + access unit); public for tests and replay tools.
    pub fn new(access_unit: &[u8], width: usize, height: usize, key_frame: bool, source_timestamp: Option<Instant>, sequence: u64) -> H264Packet {
        let mut buffer = Vec::with_capacity(H264_HEADER_SIZE + access_unit.len());
        buffer.extend_from_slice(&h264_header(width, height, key_frame, access_unit.len()));
        buffer.extend_from_slice(access_unit);
        H264Packet(Arc::new(PacketInner { buffer, key_frame, source_timestamp, sequence }))
    }

    /// Header and access unit, as sent.
    pub fn bytes(&self) -> &[u8] {
        &self.0.buffer
    }

    pub fn access_unit(&self) -> &[u8] {
        &self.0.buffer[H264_HEADER_SIZE..]
    }

    pub fn key_frame(&self) -> bool {
        self.0.key_frame
    }

    /// Encoder output count: a viewer that sees a gap must have restarted at a keyframe.
    pub fn sequence(&self) -> u64 {
        self.0.sequence
    }

    /// When the oldest change in this frame was decoded; `None` for a forced keyframe of
    /// an unchanged screen.
    pub fn source_timestamp(&self) -> Option<Instant> {
        self.0.source_timestamp
    }
}

impl AsRef<[u8]> for H264Packet {
    fn as_ref(&self) -> &[u8] {
        &self.0.buffer
    }
}

impl Deref for H264Packet {
    type Target = [u8];

    fn deref(&self) -> &[u8] {
        &self.0.buffer
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn copy_frame_pads_odd_sizes() {
        let (w, h) = (3, 3);
        let px: Vec<u16> = (1..=9).collect();
        let stride = 10;
        let mut dst = vec![0u8; stride * 4];
        copy_frame(&px, w, h, &mut dst, stride);
        let row = |y: usize| -> Vec<u16> { (0..4).map(|x| u16::from_le_bytes([dst[y * stride + 2 * x], dst[y * stride + 2 * x + 1]])).collect() };
        assert_eq!(row(0), [1, 2, 3, 3]);
        assert_eq!(row(2), [7, 8, 9, 9]);
        assert_eq!(row(3), [7, 8, 9, 9]);
    }

    #[test]
    fn packet_bytes() {
        let p = H264Packet::new(&[0, 0, 0, 1, 0x65], 1280, 1024, true, None, 7);
        assert_eq!(&p.bytes()[..12], &h264_header(1280, 1024, true, 5));
        assert_eq!(p.access_unit(), &[0, 0, 0, 1, 0x65]);
        assert_eq!((p.key_frame(), p.sequence()), (true, 7));
    }

    // Who gets which frame, without the encoder: a joining viewer waits for an IDR,
    // P-frames skip viewers waiting for one, a full queue asks for one, and forced IDRs
    // are at least MIN_KEY_FRAME_INTERVAL apart.
    #[test]
    fn key_frame_logic() {
        let inner = Inner {
            store: FrameStore::new(64 * 64, 64, 64),
            options: H264Options::default(),
            available: OnceLock::new(),
            wake: Arc::new(Signal::default()),
            state: Mutex::new(State { subscribers: Vec::new(), next_id: 1, running: None, thread: None, key_frame_requested: false }),
        };
        let join = |id| {
            lock(&inner.state).subscribers.push(Subscriber { id, queue: VecDeque::new(), waker: None, needs_key_frame: true });
        };
        let frame = |key| H264Packet::new(&[0, 0, 0, 1], 64, 64, key, None, 0);
        // (needs_key_frame, queued frames) of each viewer.
        let viewers = || lock(&inner.state).subscribers.iter().map(|s| (s.needs_key_frame, s.queue.len())).collect::<Vec<_>>();

        assert_eq!(inner.ready_state(), None);
        join(1);
        assert_eq!(inner.ready_state(), Some((true, false)));
        inner.deliver(frame(false));
        assert_eq!(viewers(), [(true, 0)]);
        inner.deliver(frame(true));
        assert_eq!(viewers(), [(false, 1)]);
        assert_eq!(inner.ready_state(), Some((false, true)));

        join(2);
        assert_eq!(inner.ready_state(), Some((true, true)));
        inner.deliver(frame(false));
        assert_eq!(viewers(), [(false, 2), (true, 0)]);
        inner.deliver(frame(true));
        assert_eq!(viewers(), [(false, 3), (false, 1)]);

        // Viewer 1 fills its queue: it is no longer ready, and the next frame it cannot
        // take makes it wait for an IDR.
        inner.deliver(frame(false));
        assert_eq!(viewers(), [(false, MAX_QUEUED_FRAMES), (false, 2)]);
        assert_eq!(inner.ready_state(), Some((false, true)));
        inner.deliver(frame(false));
        assert_eq!(viewers(), [(true, MAX_QUEUED_FRAMES), (false, 3)]);

        // A requested keyframe is pending until one is delivered; until then the viewers
        // that are up to date still get P-frames.
        lock(&inner.state).subscribers[0].queue.clear();
        inner.request_key_frame();
        assert_eq!(inner.ready_state(), Some((true, true)));
        inner.deliver(frame(false));
        assert_eq!(viewers(), [(true, 0), (false, 4)]);
        inner.deliver(frame(true));
        assert!(!lock(&inner.state).key_frame_requested);
        assert_eq!(viewers(), [(false, 1), (true, 4)]);

        // A failed encode lost a frame for everyone: only an IDR helps.
        for subscriber in &mut lock(&inner.state).subscribers {
            subscriber.queue.clear();
            subscriber.needs_key_frame = false;
        }
        let mut failures = 0;
        encode_failed(&inner, &mut failures, io::Error::other("test")).unwrap();
        assert_eq!(inner.ready_state(), Some((true, false)));

        let now = Instant::now();
        let ago = |ms| Some(now - Duration::from_millis(ms));
        for (needs, last, due) in
            [(false, None, false), (true, None, true), (true, ago(0), false), (true, ago(999), false), (true, ago(1000), true), (false, ago(5000), false)]
        {
            assert_eq!(key_frame_due(needs, last, now), due, "{needs} {last:?}");
        }
    }

    // Without the encoder the stream ends right away (the HTTP layer checks
    // is_available first and answers 404).
    #[test]
    fn ends_without_encoder() {
        let store = FrameStore::new(64 * 64, 64, 64);
        let hub = H264Hub::new(store, H264Options { device: "/nonexistent/video11".into(), ..H264Options::default() });
        assert!(!hub.is_available());
        let sub = hub.subscribe();
        assert!(matches!(sub.next_blocking(Some(Duration::from_secs(5))), Some(None)));
        drop(sub);
        assert_eq!(hub.viewers(), 0);
    }

    #[test]
    fn next_waits_takes_in_order_and_ends() {
        struct Woken(AtomicBool);
        impl std::task::Wake for Woken {
            fn wake(self: Arc<Self>) {
                self.0.store(true, Ordering::Release);
            }
        }

        let options = H264Options { device: "/nonexistent/video11".into(), ..H264Options::default() };
        let hub = H264Hub::new(FrameStore::new(64 * 64, 64, 64), options);
        lock(&hub.inner.state).subscribers.push(Subscriber { id: 1, queue: VecDeque::new(), waker: None, needs_key_frame: true });
        let viewer = H264Subscription { hub: hub.inner.clone(), id: 1 };
        let woken = Arc::new(Woken(AtomicBool::new(false)));
        let waker = Waker::from(woken.clone());
        let mut cx = std::task::Context::from_waker(&waker);
        let mut poll = || std::pin::pin!(viewer.next()).poll(&mut cx).map(|packet| packet.map(|p| p.sequence()));

        assert_eq!(poll(), Poll::Pending);
        for n in 1..=3 {
            hub.inner.deliver(H264Packet::new(&[0, 0, 0, 1], 64, 64, n == 1, None, n));
        }
        assert!(woken.0.swap(false, Ordering::AcqRel));
        for n in 1..=3 {
            assert_eq!(poll(), Poll::Ready(Some(n)));
        }
        assert_eq!(poll(), Poll::Pending);

        // The encoder fails: here it does not even open.
        run(hub.inner.clone(), Arc::new(AtomicBool::new(false)), None);
        assert!(woken.0.load(Ordering::Acquire));
        assert_eq!(poll(), Poll::Ready(None));
    }
}
