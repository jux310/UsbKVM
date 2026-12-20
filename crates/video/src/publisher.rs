//! Copies what the decoder drew into the viewers' [`FrameStore`], on its own thread.
//!
//! The decoder only reports each transfer ([`Publisher::on_transfer_processed`]); the
//! publisher diffs the decoder's framebuffer when the store has a consumer waiting for a
//! change ([`FrameStore::request_update`]) or a [`Publisher::flush`] is pending, so
//! updates coalesce while the encoders are busy and none is ever dropped.
//!
//! Frames are taken at a consistent point. The decoder holds the source mutex for each
//! transfer. When the host sends frame syncs (register updates) at least every 200 ms
//! and the last transfer did not end with one, the publisher waits for the next sync and
//! diffs while the decoder is paused right at it ([`Publisher::on_frame_sync`]); if the
//! host goes quiet first (8 ms without a transfer) or the wait times out (1.5 sync
//! intervals + 5 ms, at most 80 ms), it publishes what is there. The decoder never
//! waits longer than 200 ms at a sync for the publisher to start.
//!
//! Lock order: the frame lock ([`FrameStore::lock`]) before the source mutex, never the
//! reverse. An encoder holds the frame lock while it copies; holding the source mutex
//! meanwhile would stop the decoder and stall the USB receive loop.
//!
//! Decoder contract (also for a parallel decoder's commit thread): apply each transfer
//! while holding the source mutex, call [`Publisher::on_frame_sync`] with the locked
//! source at every frame sync (register 0xff set to non-zero) on that thread, and call
//! [`Publisher::on_transfer_processed`] after releasing the mutex.

use crate::source::{Frame16, FrameSource, SourceLock, Written};
use crate::stats::{self, Counter};
use crate::store::{FrameGuard, FrameStore};
use crate::sync::{Notifier, Until, lock, wait, wait_timeout};
use crate::tiles::{DirtyTiles, TILE_HEIGHT_SHIFT, column_mask};
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock, Weak};
use std::task::{Context, Poll};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

// The host counts as sending frame syncs while they come at least this often.
const MAX_SYNC_INTERVAL: u64 = 200_000_000;
// Longest wait for a frame sync before publishing anyway.
const MAX_SYNC_WAIT: u64 = 80_000_000;
// No transfer for this long means the host finished sending for now.
const IDLE_TIME: u64 = 8_000_000;
// The decoder never waits longer than this at a frame sync for the publisher to start.
const MAX_DECODER_STALL: Duration = Duration::from_millis(200);
// After a pause longer than this the sync rate is unknown again.
const SYNC_RATE_RESET: u64 = 1_000_000_000;

fn now_ns() -> u64 {
    static EPOCH: OnceLock<Instant> = OnceLock::new();
    // Starts at 1 s so that "never" (0) is always long ago.
    EPOCH.get_or_init(Instant::now).elapsed().as_nanos() as u64 + 1_000_000_000
}

/// Publisher settings.
#[derive(Clone, Copy, Debug)]
pub struct PublisherOptions {
    /// Wait for the host's frame syncs before publishing (`--frame-sync`, on by default).
    pub wait_for_frame_syncs: bool,
    /// Always compare the whole screen (`USBKVM_FULL_DIFF=1`).
    pub always_full_diff: bool,
    /// After every partial diff, check the whole screen matches the decoder
    /// (`USBKVM_PUBLISH_CHECK=1`; costs a full compare).
    pub check_partial_diffs: bool,
}

impl Default for PublisherOptions {
    /// Frame syncs on; the two checks from the environment (`USBKVM_FULL_DIFF`,
    /// `USBKVM_PUBLISH_CHECK` set to 1).
    fn default() -> Self {
        let env = |name: &str| std::env::var(name).is_ok_and(|v| v == "1");
        PublisherOptions { wait_for_frame_syncs: true, always_full_diff: env("USBKVM_FULL_DIFF"), check_partial_diffs: env("USBKVM_PUBLISH_CHECK") }
    }
}

#[derive(Clone, Copy)]
struct SourcePtr(*mut (dyn FrameSource + 'static));

// The pointer is only used while the thread that lent it waits (see on_frame_sync);
// FrameSource is Send.
unsafe impl Send for SourcePtr {}

struct Handoff {
    // The publisher waits for a sync.
    waiting: bool,
    // The decoder is paused at a sync and lends its locked source.
    offered: Option<SourcePtr>,
    claimed: bool,
    done: bool,
}

#[derive(Default)]
struct Gate {
    dirty: bool,
    dirty_since: Option<Instant>,
    demand: bool,
    stopping: bool,
    flush_requested: u64,
    flush_taken: u64,
    // A publish is running (its changes are not in the store yet).
    publishing: bool,
}

struct Inner<L: ?Sized> {
    store: Arc<FrameStore>,
    options: PublisherOptions,

    gate: Mutex<Gate>,
    gate_cv: Condvar,
    flushed: Arc<Notifier>,

    // Written by the decoder thread.
    last_transfer_end: AtomicU64,
    last_transfer_ended_with_sync: AtomicBool,
    last_sync: AtomicU64,
    sync_interval: AtomicU64,

    waiting_for_sync: AtomicBool,
    handoff: Mutex<Handoff>,
    handoff_cv: Condvar,

    partial_diffs_checked: AtomicU64,
    partial_diff_mismatches: AtomicU64,

    source: Arc<L>,
}

/// The frame publisher thread. Stops on drop.
pub struct Publisher<L: SourceLock + ?Sized> {
    inner: Arc<Inner<L>>,
    thread: Option<JoinHandle<()>>,
}

impl<L: SourceLock + ?Sized> Publisher<L> {
    /// Starts the publisher thread and registers it as the store's update callback.
    /// `source` is the lock the decoder holds for each transfer (for example
    /// `Arc<Mutex<D>>` with `D: FrameSource`).
    pub fn new(source: Arc<L>, store: Arc<FrameStore>, options: PublisherOptions) -> Publisher<L> {
        let inner = Arc::new(Inner {
            source,
            store: store.clone(),
            options,
            gate: Mutex::new(Gate::default()),
            gate_cv: Condvar::new(),
            flushed: Arc::new(Notifier::default()),
            last_transfer_end: AtomicU64::new(0),
            last_transfer_ended_with_sync: AtomicBool::new(false),
            last_sync: AtomicU64::new(0),
            sync_interval: AtomicU64::new(0),
            waiting_for_sync: AtomicBool::new(false),
            handoff: Mutex::new(Handoff { waiting: false, offered: None, claimed: false, done: false }),
            handoff_cv: Condvar::new(),
            partial_diffs_checked: AtomicU64::new(0),
            partial_diff_mismatches: AtomicU64::new(0),
        });

        let weak: Weak<Inner<L>> = Arc::downgrade(&inner);
        store.set_update_requested(Some(Arc::new(move || {
            if let Some(inner) = weak.upgrade() {
                inner.on_update_requested();
            }
        })));

        let thread_inner = inner.clone();
        let thread = std::thread::Builder::new().name("frame publisher".into()).spawn(move || thread_inner.run()).expect("spawn the frame publisher");
        Publisher { inner, thread: Some(thread) }
    }

    /// Call after each decoded transfer, on the decoder thread, without holding the source
    /// mutex. `ends_with_frame_sync`: the transfer ended with a frame sync, so the frame
    /// is complete. `only_frame_sync`: the transfer only carried frame syncs: no pixels
    /// changed (`displaylink::ends_with_frame_sync` and `only_frame_sync` tell them).
    pub fn on_transfer_processed(&self, ends_with_frame_sync: bool, only_frame_sync: bool) {
        let inner = &self.inner;
        inner.last_transfer_ended_with_sync.store(ends_with_frame_sync, Ordering::Release);
        inner.last_transfer_end.store(now_ns(), Ordering::Release);
        if only_frame_sync {
            return;
        }

        let mut gate = lock(&inner.gate);
        if !gate.dirty {
            gate.dirty = true;
            gate.dirty_since = Some(Instant::now());
        }

        if gate.demand || gate.flush_requested > gate.flush_taken {
            inner.gate_cv.notify_all();
        }
    }

    /// Call at every frame sync, on the decoder thread, with the source it holds locked
    /// (for example from the device's register-0xff handler, or right after `process`
    /// when the device reports a sync). When the publisher waits for a sync, this lends
    /// it `source` and returns once the publisher has copied the frame (the decoder waits
    /// at most 200 ms for the publisher to start).
    pub fn on_frame_sync(&self, source: &mut dyn FrameSource) {
        let inner = &self.inner;
        let now = now_ns();
        let interval = now.saturating_sub(inner.last_sync.load(Ordering::Acquire));
        let previous = inner.sync_interval.load(Ordering::Relaxed);
        let updated = if interval > SYNC_RATE_RESET {
            0
        } else if previous == 0 {
            interval
        } else {
            (previous * 7 + interval) / 8
        };
        inner.sync_interval.store(updated, Ordering::Release);
        inner.last_sync.store(now, Ordering::Release);

        if !inner.waiting_for_sync.load(Ordering::Acquire) {
            return;
        }

        let mut handoff = lock(&inner.handoff);
        if !handoff.waiting || handoff.offered.is_some() {
            return;
        }

        // Let the publisher diff the framebuffer as it is at this sync.
        let start = Instant::now();
        // SAFETY (of the lifetime erasure): the pointer is withdrawn or released before
        // this function returns, see the loop below.
        handoff.offered = Some(SourcePtr(unsafe { std::mem::transmute::<*mut (dyn FrameSource + '_), *mut (dyn FrameSource + 'static)>(source) }));
        handoff.claimed = false;
        handoff.done = false;
        inner.handoff_cv.notify_all();
        let deadline = start + MAX_DECODER_STALL;
        while !handoff.done {
            if handoff.claimed {
                // The publisher is reading `source`: it must finish before we return.
                handoff = wait(&inner.handoff_cv, handoff);
            } else {
                let now = Instant::now();
                if now >= deadline {
                    break;
                }
                handoff = wait_timeout(&inner.handoff_cv, handoff, deadline - now);
            }
        }

        handoff.offered = None;
        handoff.claimed = false;
        handoff.done = false;
        drop(handoff);
        stats::add_duration(Counter::decoder_stall_ns, start.elapsed());
    }

    /// Completes once everything decoded so far is in the frame store. Also waits for a
    /// publish in progress, so a screenshot right after does not miss the newest changes.
    pub fn flush(&self) -> FlushWaiter {
        let inner = &self.inner;
        let mut gate = lock(&inner.gate);
        if !gate.dirty && !gate.publishing {
            return FlushWaiter { flushed: inner.flushed.clone(), target: 0, key: None };
        }

        gate.flush_requested += 1;
        let target = gate.flush_requested;
        inner.gate_cv.notify_all();
        FlushWaiter { flushed: inner.flushed.clone(), target, key: None }
    }

    /// Partial diffs checked and how many of them missed a change (with
    /// [`PublisherOptions::check_partial_diffs`]).
    pub fn partial_diff_checks(&self) -> (u64, u64) {
        (self.inner.partial_diffs_checked.load(Ordering::Relaxed), self.inner.partial_diff_mismatches.load(Ordering::Relaxed))
    }
}

impl<L: SourceLock + ?Sized> Drop for Publisher<L> {
    fn drop(&mut self) {
        self.inner.store.set_update_requested(None);
        lock(&self.inner.gate).stopping = true;
        self.inner.gate_cv.notify_all();
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// Waits until a [`Publisher::flush`] completed; blocking or async.
pub struct FlushWaiter {
    flushed: Arc<Notifier>,
    target: u64,
    key: Option<u64>,
}

impl FlushWaiter {
    /// Returns whether the flush completed (false on timeout).
    pub fn wait_timeout(&self, timeout: Duration) -> bool {
        self.flushed.wait(Until::AtLeast(self.target), Some(timeout))
    }
}

impl Future for FlushWaiter {
    type Output = ();

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<()> {
        let this = &mut *self;
        this.flushed.poll(Until::AtLeast(this.target), &mut this.key, cx)
    }
}

impl Drop for FlushWaiter {
    fn drop(&mut self) {
        self.flushed.forget(self.key);
    }
}

struct Scratch {
    tiles: DirtyTiles,
    // Candidate tile columns of each pixel row; all zero between calls.
    row_columns: Vec<u64>,
}

// Ends the decoder's pause at a sync even if the diff unwinds.
struct SyncRelease<'a, L: ?Sized> {
    inner: &'a Inner<L>,
}

impl<L: ?Sized> Drop for SyncRelease<'_, L> {
    fn drop(&mut self) {
        let mut handoff = lock(&self.inner.handoff);
        handoff.done = true;
        handoff.waiting = false;
        self.inner.waiting_for_sync.store(false, Ordering::Release);
        drop(handoff);
        self.inner.handoff_cv.notify_all();
    }
}

impl<L: SourceLock + ?Sized> Inner<L> {
    fn on_update_requested(&self) {
        let mut gate = lock(&self.gate);
        gate.demand = true;
        if gate.dirty {
            self.gate_cv.notify_all();
        }
    }

    fn run(&self) {
        let mut scratch = Scratch { tiles: DirtyTiles::new(), row_columns: Vec::new() };
        loop {
            let (dirty_since, had_demand, flush_target) = {
                let mut gate = lock(&self.gate);
                while !gate.stopping && !(gate.dirty && (gate.demand || gate.flush_requested > gate.flush_taken)) {
                    gate = wait(&self.gate_cv, gate);
                }

                if gate.stopping {
                    break;
                }

                // Clear before diffing: a transfer that ends during the diff marks it dirty again.
                gate.dirty = false;
                let had_demand = gate.demand;
                gate.demand = false;
                gate.flush_taken = gate.flush_requested;
                gate.publishing = true;
                (gate.dirty_since.take(), had_demand, gate.flush_taken)
            };

            let updated = self.publish(&mut scratch, dirty_since);
            let flushed = {
                let mut gate = lock(&self.gate);
                gate.publishing = false;
                if !updated && had_demand {
                    // Nobody was woken, so the consumers are still waiting.
                    gate.demand = true;
                }
                if gate.dirty {
                    flush_target
                } else {
                    // Flushes asked for during this publish found nothing new to wait for.
                    gate.flush_taken = gate.flush_requested;
                    gate.flush_requested
                }
            };

            self.flushed.raise_to(flushed);
        }

        let requested = lock(&self.gate).flush_requested;
        self.flushed.raise_to(requested);
    }

    fn publish(&self, scratch: &mut Scratch, dirty_since: Option<Instant>) -> bool {
        // The frame lock first (see the module documentation).
        let mut frame = self.store.lock();
        let mut start = None;
        let mut copy_start = Instant::now();
        let mut updated = false;
        let mut wait = None;
        self.source.with_source(&mut |source| {
            start = Some(Instant::now());
            let start_ns = now_ns();
            let sync_interval = self.sync_interval.load(Ordering::Acquire);
            if self.options.wait_for_frame_syncs
                && start_ns.saturating_sub(self.last_sync.load(Ordering::Acquire)) < MAX_SYNC_INTERVAL
                && sync_interval > 0
                && sync_interval < MAX_SYNC_INTERVAL
                && !self.last_transfer_ended_with_sync.load(Ordering::Acquire)
            {
                // Set while the decoder is held off, so it cannot pass a sync unseen.
                let mut handoff = lock(&self.handoff);
                handoff.waiting = true;
                self.waiting_for_sync.store(true, Ordering::Release);
                wait = Some((start_ns, MAX_SYNC_WAIT.min(sync_interval * 3 / 2 + 5_000_000)));
            } else {
                copy_start = Instant::now();
                updated = self.diff(source, &mut frame, scratch, dirty_since);
            }
        });

        if let Some((start_ns, timeout)) = wait {
            match self.wait_for_frame_sync(start_ns, timeout) {
                Some(pointer) => {
                    copy_start = Instant::now();
                    let _release = SyncRelease { inner: self };
                    // SAFETY: the decoder thread lent this pointer from the `&mut` it holds
                    // (with its lock taken) and stays blocked in on_frame_sync until
                    // `_release` sets `done`, so this is the only access meanwhile.
                    let source = unsafe { &mut *pointer.0 };
                    updated = self.diff(source, &mut frame, scratch, dirty_since);
                }
                None => self.source.with_source(&mut |source| {
                    copy_start = Instant::now();
                    updated = self.diff(source, &mut frame, scratch, dirty_since);
                }),
            }
        }
        drop(frame);

        stats::add(Counter::frames_copied, 1);
        stats::add_duration(Counter::frame_copy_ns, copy_start.elapsed());
        stats::add_duration(Counter::publish_wait_ns, copy_start.saturating_duration_since(start.unwrap_or(copy_start)));
        updated
    }

    // Without the source mutex: wait until the decoder reaches a frame sync, the host goes
    // idle or the timeout expires. Returns the lent source at a sync.
    fn wait_for_frame_sync(&self, start: u64, timeout: u64) -> Option<SourcePtr> {
        let deadline = start + timeout;
        let mut handoff = lock(&self.handoff);
        loop {
            if let (Some(pointer), false) = (handoff.offered, handoff.claimed) {
                handoff.claimed = true;
                stats::add(Counter::sync_publishes, 1);
                return Some(pointer);
            }

            let now = now_ns();
            let idle_at = self.last_transfer_end.load(Ordering::Acquire) + IDLE_TIME;
            if now >= idle_at {
                break;
            }

            if now >= deadline {
                stats::add(Counter::sync_timeouts, 1);
                break;
            }

            handoff = wait_timeout(&self.handoff_cv, handoff, Duration::from_nanos(idle_at.min(deadline) - now));
        }

        handoff.waiting = false;
        self.waiting_for_sync.store(false, Ordering::Release);
        None
    }

    fn diff(&self, source: &mut dyn FrameSource, frame: &mut FrameGuard<'_>, scratch: &mut Scratch, dirty_since: Option<Instant>) -> bool {
        let mut updated = false;
        let mut valid = false;
        if let Some(plane) = source.frame16() {
            let (width, height, stride) = (plane.width, plane.height, plane.stride);
            if width > 0 && height > 0 && stride >= width && width * height <= self.store.max_pixels() && plane.pixels.len() >= (height - 1) * stride + width {
                valid = true;
                let mut resized = false;
                if frame.width() != width || frame.height() != height {
                    log::debug!("Resizing screen to {width}x{height}");
                    frame.resize(width, height);
                    updated = true;
                    resized = true;
                }

                let tiles = &mut scratch.tiles;
                tiles.reset(width, height);
                let result =
                    copy_written(&plane, source.written(), frame.pixels_mut(), tiles, &mut scratch.row_columns, self.options.always_full_diff || resized);
                let mut changed = result.changed;
                if !result.full && self.options.check_partial_diffs {
                    self.partial_diffs_checked.fetch_add(1, Ordering::Relaxed);
                    stats::add(Counter::partial_diffs_checked, 1);
                    let destination = frame.pixels_mut();
                    let same = (0..height).all(|y| plane.pixels[y * stride..y * stride + width] == destination[y * width..(y + 1) * width]);
                    if !same {
                        if self.partial_diff_mismatches.fetch_add(1, Ordering::Relaxed) == 0 {
                            log::error!("Partial diff missed a change: the decoder wrote outside the recorded ranges");
                        }
                        stats::add(Counter::partial_diff_mismatches, 1);
                        copy_changed(plane.pixels, stride, destination, width, height, tiles);
                        changed = true;
                    }
                }

                if changed {
                    frame.update(tiles, dirty_since);
                    updated = true;
                }

                if result.full {
                    stats::add(Counter::full_diffs, 1);
                }
            }
        }

        if valid {
            source.clear_written();
        } else {
            // Nothing could be compared: compare everything next time.
            source.mark_all_written();
        }

        updated
    }
}

/// Result of [`copy_written`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CopyResult {
    /// Some pixels differed (their tiles are marked).
    pub changed: bool,
    /// The whole screen was compared.
    pub full: bool,
}

/// Like [`copy_changed`], but only compares the rows and tile columns the decoder wrote
/// (`written`). Compares everything when `written` is [`Written::All`], `force_full` is
/// set or more than half of the plane was written, where the full pass is as cheap.
/// The destination (packed, `plane.width` per line) stays identical to the plane:
/// outside the written bytes nothing can have changed since the last diff.
/// `row_columns` is scratch space (all zero between calls).
pub fn copy_written(
    plane: &Frame16<'_>,
    written: Written<'_>,
    destination: &mut [u16],
    tiles: &mut DirtyTiles,
    row_columns: &mut Vec<u64>,
    force_full: bool,
) -> CopyResult {
    let (width, height, stride) = (plane.width, plane.height, plane.stride);
    let stride_bytes = stride * 2;
    let plane_bytes = stride_bytes * height;
    let base = plane.base_offset;
    let full = force_full
        || match written {
            Written::All => true,
            Written::Chunks(map) => map.count_chunks(base, base + plane_bytes) * crate::source::CHUNK_BYTES * 2 > plane_bytes,
        };

    if full {
        return CopyResult { changed: copy_changed(plane.pixels, stride, destination, width, height, tiles), full: true };
    }

    if written.is_empty() {
        return CopyResult { changed: false, full: false };
    }

    if row_columns.len() < height {
        row_columns.resize(height, 0);
    }

    let shift = tiles.tile_width_shift();
    let mut first_row = usize::MAX;
    let mut last_row = 0;
    let mut any = false;
    // Marks the tile columns of plane bytes start..end (relative to the plane).
    let mut mark = |mut start: usize, end: usize| {
        // A range can cross a row boundary when the stride is not a multiple of 64.
        while start < end {
            let row = start / stride_bytes;
            let row_start = row * stride_bytes;
            let x0 = (start - row_start) >> 1;
            let x1 = ((end - row_start).min(stride_bytes) + 1) >> 1;
            if x0 < width {
                let x1 = x1.min(width);
                row_columns[row] |= column_mask(x0 >> shift, (x1 - 1) >> shift);
                first_row = first_row.min(row);
                last_row = last_row.max(row);
                any = true;
            }
            start = row_start + stride_bytes;
        }
    };

    let clip = |start: usize, end: usize| -> Option<(usize, usize)> {
        let start = start.max(base) - base;
        let end = end.min(base + plane_bytes).saturating_sub(base);
        (start < end).then_some((start, end))
    };

    match written {
        Written::Chunks(map) => map.for_each_chunk(base, base + plane_bytes, |s, e| {
            if let Some((s, e)) = clip(s, e) {
                mark(s, e);
            }
        }),
        Written::All => unreachable!("handled as a full diff"),
    }

    if !any {
        return CopyResult { changed: false, full: false };
    }

    let tile_width = 1 << shift;
    let mut changed = false;
    for y in first_row..=last_row {
        let mut candidates = row_columns[y];
        if candidates == 0 {
            continue;
        }

        row_columns[y] = 0;
        let source_line = &plane.pixels[y * stride..];
        let destination_line = &mut destination[y * width..(y + 1) * width];
        let mut columns = 0u64;
        while candidates != 0 {
            let column = candidates.trailing_zeros() as usize;
            candidates &= candidates - 1;
            let x = column << shift;
            let count = tile_width.min(width - x);
            let s = &source_line[x..x + count];
            let d = &mut destination_line[x..x + count];
            if s != d {
                d.copy_from_slice(s);
                columns |= 1 << column;
            }
        }

        if columns != 0 {
            tiles.mark_row(y >> TILE_HEIGHT_SHIFT, columns);
            changed = true;
        }
    }

    CopyResult { changed, full: false }
}

/// Copies the pixels of `source` (`source_stride` pixels per line) that differ from
/// `destination` (packed, `width` per line) and marks their tiles. Returns whether
/// anything changed. `tiles` must have the width x height geometry.
pub fn copy_changed(source: &[u16], source_stride: usize, destination: &mut [u16], width: usize, height: usize, tiles: &mut DirtyTiles) -> bool {
    assert!(source_stride >= width, "stride below width");
    assert!(height == 0 || source.len() >= (height - 1) * source_stride + width, "source too small");
    assert!(destination.len() >= width * height, "destination too small");
    assert!(tiles.width() == width && tiles.height() == height, "tile geometry does not match");
    let tile_width = tiles.tile_width();
    let mut changed = false;
    for y in 0..height {
        let source_line = &source[y * source_stride..y * source_stride + width];
        let destination_line = &mut destination[y * width..(y + 1) * width];
        let mut columns = 0u64;
        for (column, (s, d)) in source_line.chunks(tile_width).zip(destination_line.chunks_mut(tile_width)).enumerate() {
            if s != d {
                d.copy_from_slice(s);
                columns |= 1 << column;
            }
        }

        if columns != 0 {
            tiles.mark_row(y >> TILE_HEIGHT_SHIFT, columns);
            changed = true;
        }
    }

    changed
}

#[cfg(test)]
#[path = "publisher_tests.rs"]
mod tests;
