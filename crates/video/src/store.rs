//! The screen shown to viewers: the published RGB565 frame, its
//! update count, the tiles of the last changes, per-encoder change accumulators
//! ([`Client`]) and waiters for the next change.
//!
//! Locks: the frame lock ([`FrameStore::lock`]) comes before the decoder's lock, never
//! the other way round (see [`Publisher`](crate::Publisher)), and before the store's
//! internal client lock.

use crate::sync::{Notifier, Until, lock};
use crate::tiles::{DirtyTiles, Rect};
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, RwLock};
use std::task::{Context, Poll};
use std::time::{Duration, Instant};

const CHANGE_HISTORY_LENGTH: usize = 64;

type Callback = Arc<dyn Fn() + Send + Sync>;

/// The published screen. Share it as `Arc<FrameStore>`.
pub struct FrameStore {
    max_pixels: usize,
    frame: Mutex<FrameData>,
    shared: Mutex<Shared>,
    // Changed only with both locks held; readable without them.
    update_count: AtomicU32,
    size: AtomicU64,
    updates: Arc<Notifier>,
    update_requested: RwLock<Option<Callback>>,
}

struct FrameData {
    pixels: Vec<u16>,
    width: usize,
    height: usize,
}

struct Shared {
    clients: Vec<ClientState>,
    next_client: u64,
    // The tiles of the last published changes, indexed by update count.
    history: Vec<ChangeRecord>,
}

struct ClientState {
    id: u64,
    dirty: DirtyTiles,
    since: Option<Instant>,
    changed: Option<Callback>,
}

#[derive(Default)]
struct ChangeRecord {
    timestamp: Option<Instant>,
    tiles: DirtyTiles,
}

/// Result of [`FrameStore::changed_since`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ChangeSince {
    /// A matching update exists after the given update count.
    pub changed: bool,
    /// The update count now.
    pub update_count: u32,
    /// When the newest matching update was published.
    pub last_change: Option<Instant>,
}

impl ClientState {
    fn add(&mut self, tiles: &DirtyTiles, timestamp: Option<Instant>) {
        self.dirty.include(tiles);
        if self.since.is_none() || matches!((timestamp, self.since), (Some(t), Some(s)) if t < s) {
            self.since = timestamp;
        }
    }

    fn reset(&mut self, width: usize, height: usize) {
        self.dirty.reset(width, height);
        self.dirty.set_all();
        if self.since.is_none() {
            self.since = Some(Instant::now());
        }
    }
}

impl FrameStore {
    /// A black `initial_width` x `initial_height` screen; frames up to `max_pixels`.
    pub fn new(max_pixels: usize, initial_width: usize, initial_height: usize) -> Arc<FrameStore> {
        assert!(max_pixels >= 1, "max_pixels must be at least 1");
        let store = Arc::new(FrameStore {
            max_pixels,
            // Zeroed allocation: pages are only touched when written.
            frame: Mutex::new(FrameData { pixels: vec![0; max_pixels], width: 0, height: 0 }),
            shared: Mutex::new(Shared { clients: Vec::new(), next_client: 1, history: (0..CHANGE_HISTORY_LENGTH).map(|_| ChangeRecord::default()).collect() }),
            update_count: AtomicU32::new(0),
            size: AtomicU64::new(0),
            updates: Arc::new(Notifier::default()),
            update_requested: RwLock::new(None),
        });
        store.lock().resize(initial_width, initial_height);
        store
    }

    pub fn max_pixels(&self) -> usize {
        self.max_pixels
    }

    /// Incremented on every published change (wraps). Read without the lock.
    pub fn update_count(&self) -> u32 {
        self.update_count.load(Ordering::Acquire)
    }

    /// Screen width and height, read without the lock (may change right after).
    pub fn size(&self) -> (usize, usize) {
        let size = self.size.load(Ordering::Acquire);
        ((size >> 32) as usize, (size & 0xffff_ffff) as usize)
    }

    /// Takes the frame lock (blocking; the publisher holds it while it waits for a
    /// frame sync, up to about 100 ms). Async callers should use a blocking thread.
    pub fn lock(&self) -> FrameGuard<'_> {
        // The count only changes under the frame lock: read it after taking the lock, so
        // a change published while this caller waited is not taken for its own.
        let data = lock(&self.frame);
        FrameGuard { store: self, start_count: self.update_count(), data: Some(data) }
    }

    /// Asks the publisher to publish what the decoder drew (it only diffs on demand).
    pub fn request_update(&self) {
        let callback = self.update_requested.read().unwrap_or_else(|e| e.into_inner()).clone();
        if let Some(callback) = callback {
            callback();
        }
    }

    /// Sets the callback [`request_update`](Self::request_update) calls (the publisher's).
    pub fn set_update_requested(&self, callback: Option<Arc<dyn Fn() + Send + Sync>>) {
        *self.update_requested.write().unwrap_or_else(|e| e.into_inner()) = callback;
    }

    /// Completes on the next published change after this call, and asks the publisher
    /// for one. Take the waiter before checking the screen, so a change in between is
    /// not missed.
    pub fn update_waiter(&self) -> UpdateWaiter {
        let waiter = UpdateWaiter { updates: self.updates.clone(), start: self.updates.value(), key: None };
        self.request_update();
        waiter
    }

    /// Whether the screen was updated after the update count `since`, optionally only
    /// inside `region` = (x1, y1, x2, y2), exclusive ends, matched at tile granularity.
    /// Updates older than the history (64) are assumed to match.
    pub fn changed_since(&self, since: u32, region: Option<(i64, i64, i64, i64)>) -> ChangeSince {
        let shared = lock(&self.shared);
        let current = self.update_count();
        let mut result = ChangeSince { changed: false, update_count: current, last_change: None };
        let pending = current.wrapping_sub(since) as i32;
        if pending <= 0 {
            return result;
        }

        let pending = pending as usize;
        let available = pending.min(CHANGE_HISTORY_LENGTH);
        for i in 0..available {
            let record = &shared.history[current.wrapping_sub(i as u32) as usize % CHANGE_HISTORY_LENGTH];
            if region.is_none_or(|(x1, y1, x2, y2)| record.tiles.intersects(x1, y1, x2, y2)) {
                result.changed = true;
                result.last_change = record.timestamp;
                return result;
            }
        }

        if pending > CHANGE_HISTORY_LENGTH {
            // Older updates are unknown: report a change dated at the oldest known update.
            let oldest = current.wrapping_sub(CHANGE_HISTORY_LENGTH as u32 - 1) as usize % CHANGE_HISTORY_LENGTH;
            result.changed = true;
            result.last_change = shared.history[oldest].timestamp;
        }

        result
    }

    /// The tiles changed by the updates after the update count `since`, or `None` when
    /// some of them are older than the history (64). Empty when nothing changed.
    pub fn changed_tiles_since(&self, since: u32) -> Option<DirtyTiles> {
        // The size under the history lock: `resize` changes both under it.
        let shared = lock(&self.shared);
        let (width, height) = self.size();
        let current = self.update_count();
        let mut tiles = DirtyTiles::with_size(width, height);
        let pending = current.wrapping_sub(since) as i32;
        if pending <= 0 {
            return Some(tiles);
        }
        if pending as usize > CHANGE_HISTORY_LENGTH {
            return None;
        }
        for i in 0..pending as usize {
            tiles.include(&shared.history[current.wrapping_sub(i as u32) as usize % CHANGE_HISTORY_LENGTH].tiles);
        }
        Some(tiles)
    }

    /// A change accumulator for one encoder; `changed` runs after each published change,
    /// outside the frame lock.
    pub fn create_client(self: &Arc<Self>, changed: Option<Arc<dyn Fn() + Send + Sync>>) -> Client {
        // The size under the client lock: `resize` changes both under it.
        let mut shared = lock(&self.shared);
        let (width, height) = self.size();
        let id = shared.next_client;
        shared.next_client += 1;
        let mut state = ClientState { id, dirty: DirtyTiles::new(), since: None, changed };
        state.reset(width, height);
        shared.clients.push(state);
        Client { store: self.clone(), id }
    }

    fn record_change(&self, shared: &mut Shared, count: u32, tiles: Option<&DirtyTiles>, width: usize, height: usize) {
        let record = &mut shared.history[count as usize % CHANGE_HISTORY_LENGTH];
        record.timestamp = Some(Instant::now());
        match tiles {
            Some(tiles) => record.tiles.copy_from(tiles),
            None => {
                record.tiles.reset(width, height);
                record.tiles.set_all();
            }
        }
    }
}

/// The frame lock. Dropping it after a change wakes the update waiters and the
/// clients' callbacks.
pub struct FrameGuard<'a> {
    store: &'a FrameStore,
    start_count: u32,
    data: Option<MutexGuard<'a, FrameData>>,
}

impl FrameGuard<'_> {
    fn data(&self) -> &FrameData {
        self.data.as_ref().expect("held until drop")
    }

    fn data_mut(&mut self) -> &mut FrameData {
        self.data.as_mut().expect("held until drop")
    }

    pub fn width(&self) -> usize {
        self.data().width
    }

    pub fn height(&self) -> usize {
        self.data().height
    }

    pub fn update_count(&self) -> u32 {
        self.store.update_count()
    }

    /// The visible pixels, width * height, one line per width pixels.
    pub fn pixels(&self) -> &[u16] {
        let data = self.data();
        &data.pixels[..data.width * data.height]
    }

    /// Copies a rectangle into a packed buffer (stride = rect width).
    pub fn copy_rect(&self, rect: Rect, destination: &mut [u16]) {
        let data = self.data();
        assert!(
            rect.x <= data.width && rect.width <= data.width - rect.x && rect.y <= data.height && rect.height <= data.height - rect.y,
            "rect {rect:?} outside {}x{}",
            data.width,
            data.height
        );
        let destination = &mut destination[..rect.area()];
        if rect.width == 0 {
            return;
        }
        for (row, out) in destination.chunks_exact_mut(rect.width).enumerate() {
            let start = (rect.y + row) * data.width + rect.x;
            out.copy_from_slice(&data.pixels[start..start + rect.width]);
        }
    }

    /// The visible pixels for the publisher to write; call [`update`](Self::update) with
    /// the changed tiles afterwards.
    pub fn pixels_mut(&mut self) -> &mut [u16] {
        let data = self.data_mut();
        let len = data.width * data.height;
        &mut data.pixels[..len]
    }

    /// Records changed tiles for every client (publisher only). `timestamp`: when the
    /// oldest change in `tiles` reached the decoder.
    pub fn update(&mut self, tiles: &DirtyTiles, timestamp: Option<Instant>) {
        if tiles.is_empty() {
            return;
        }

        let store = self.store;
        let (width, height) = (self.width(), self.height());
        let mut shared = lock(&store.shared);
        for client in &mut shared.clients {
            client.add(tiles, timestamp);
        }

        let count = store.update_count().wrapping_add(1);
        store.update_count.store(count, Ordering::Release);
        store.record_change(&mut shared, count, Some(tiles), width, height);
    }

    /// Changes the screen size and marks everything as changed (publisher only).
    pub fn resize(&mut self, width: usize, height: usize) {
        assert!(width >= 1 && height >= 1, "empty screen");
        assert!(width * height <= self.store.max_pixels, "{width}x{height} above max_pixels");
        let store = self.store;
        let data = self.data_mut();
        data.width = width;
        data.height = height;
        let mut shared = lock(&store.shared);
        store.size.store(((width as u64) << 32) | height as u64, Ordering::Release);
        for client in &mut shared.clients {
            client.reset(width, height);
        }

        let count = store.update_count().wrapping_add(1);
        store.update_count.store(count, Ordering::Release);
        store.record_change(&mut shared, count, None, width, height);
    }
}

impl Drop for FrameGuard<'_> {
    fn drop(&mut self) {
        // Compared before the lock is released: a change published right after is not this
        // guard's.
        let changed = self.store.update_count() != self.start_count;
        drop(self.data.take());
        if changed {
            self.store.updates.increment();
            let callbacks: Vec<Callback> = lock(&self.store.shared).clients.iter().filter_map(|c| c.changed.clone()).collect();
            for callback in callbacks {
                callback();
            }
        }
    }
}

/// Accumulates the tiles changed since the encoder last took them. Removed on drop.
pub struct Client {
    store: Arc<FrameStore>,
    id: u64,
}

impl Client {
    /// Moves the accumulated tiles into `into` (keeping what it already holds). Takes the
    /// frame guard to prove the lock is held. Returns whether anything was taken, and
    /// when the oldest of the taken changes reached the decoder.
    pub fn take_updates(&self, _frame: &FrameGuard<'_>, into: &mut DirtyTiles) -> (bool, Option<Instant>) {
        let mut shared = lock(&self.store.shared);
        let Some(client) = shared.clients.iter_mut().find(|c| c.id == self.id) else {
            return (false, None);
        };
        let since = client.since;
        if client.dirty.is_empty() {
            return (false, since);
        }

        into.retarget(client.dirty.width(), client.dirty.height());
        into.include(&client.dirty);
        client.dirty.clear();
        client.since = None;
        (true, since)
    }
}

impl Drop for Client {
    fn drop(&mut self) {
        lock(&self.store.shared).clients.retain(|c| c.id != self.id);
    }
}

/// Waits for the next published change (see [`FrameStore::update_waiter`]). Blocking
/// with [`wait_timeout`](Self::wait_timeout) or async by awaiting it.
pub struct UpdateWaiter {
    updates: Arc<Notifier>,
    start: u64,
    key: Option<u64>,
}

impl UpdateWaiter {
    /// Returns whether a change was published (false on timeout).
    pub fn wait_timeout(&self, timeout: Duration) -> bool {
        self.updates.wait(Until::Changed(self.start), Some(timeout))
    }

    pub fn is_done(&self) -> bool {
        self.updates.value() != self.start
    }
}

impl Future for UpdateWaiter {
    type Output = ();

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<()> {
        let this = &mut *self;
        this.updates.poll(Until::Changed(this.start), &mut this.key, cx)
    }
}

impl Drop for UpdateWaiter {
    fn drop(&mut self) {
        self.updates.forget(self.key);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;

    #[test]
    fn resize_update_and_history() {
        let store = FrameStore::new(1920 * 1080, 640, 480);
        assert_eq!(store.size(), (640, 480));
        let start = store.update_count();
        let changed = Arc::new(AtomicUsize::new(0));
        let c2 = changed.clone();
        let client = store.create_client(Some(Arc::new(move || {
            c2.fetch_add(1, Ordering::SeqCst);
        })));

        // A new client starts with everything dirty.
        {
            let frame = store.lock();
            let mut taken = DirtyTiles::new();
            let (any, since) = client.take_updates(&frame, &mut taken);
            assert!(any && taken.is_all() && since.is_some());
            let (any, _) = client.take_updates(&frame, &mut taken);
            assert!(!any);
        }

        let waiter = store.update_waiter();
        assert!(!waiter.is_done());
        {
            let mut frame = store.lock();
            frame.pixels_mut()[0] = 0xffff;
            let mut tiles = DirtyTiles::with_size(640, 480);
            tiles.mark_row(0, 1);
            frame.update(&tiles, None);
        }
        assert!(waiter.wait_timeout(Duration::from_millis(10)));
        assert_eq!(changed.load(Ordering::SeqCst), 1);
        assert_eq!(store.update_count(), start.wrapping_add(1));

        let c = store.changed_since(start, Some((0, 0, 10, 10)));
        assert!(c.changed && c.last_change.is_some());
        let c = store.changed_since(start, Some((100, 100, 200, 200)));
        assert!(!c.changed);
        let c = store.changed_since(store.update_count(), None);
        assert!(!c.changed);

        {
            let frame = store.lock();
            let mut taken = DirtyTiles::new();
            let (any, _) = client.take_updates(&frame, &mut taken);
            assert!(any && !taken.is_all() && taken.intersects(0, 0, 1, 1));
            let mut out = vec![0u16; 4];
            frame.copy_rect(Rect::new(0, 0, 2, 2), &mut out);
            assert_eq!(out, [0xffff, 0, 0, 0]);
        }

        // An unchanged lock wakes nobody.
        drop(store.lock());
        assert_eq!(changed.load(Ordering::SeqCst), 1);

        // Resize marks everything for every region.
        store.lock().resize(800, 600);
        assert_eq!(store.size(), (800, 600));
        let c = store.changed_since(start.wrapping_add(1), Some((700, 500, 800, 600)));
        assert!(c.changed);
        drop(client);
        assert!(lock(&store.shared).clients.is_empty());
    }

    #[test]
    fn history_overflow_reports_change() {
        let store = FrameStore::new(64 * 64, 64, 64);
        let start = store.update_count();
        let mut tiles = DirtyTiles::with_size(64, 64);
        tiles.mark_row(0, 1);
        for _ in 0..100 {
            store.lock().update(&tiles, None);
        }
        // The region never changed in the last 64 updates, but older ones are unknown.
        let c = store.changed_since(start, Some((40, 40, 64, 64)));
        assert!(c.changed);
        let c = store.changed_since(store.update_count().wrapping_sub(10), Some((40, 40, 64, 64)));
        assert!(!c.changed);
    }

    #[test]
    fn update_waiter_async() {
        let store = FrameStore::new(64 * 64, 64, 64);
        let requested = Arc::new(AtomicUsize::new(0));
        let r2 = requested.clone();
        store.set_update_requested(Some(Arc::new(move || {
            r2.fetch_add(1, Ordering::SeqCst);
        })));
        let waiter = store.update_waiter();
        assert_eq!(requested.load(Ordering::SeqCst), 1);
        let s2 = store.clone();
        let t = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(20));
            s2.lock().resize(32, 32);
        });
        crate::sync::block_on(waiter);
        t.join().unwrap();
        assert_eq!(store.size(), (32, 32));
    }

    // Waiters dropped before a change (agent wait timeouts on a static screen) leave no
    // waker behind.
    #[test]
    fn dropped_waiters_unregister() {
        let store = FrameStore::new(64 * 64, 64, 64);
        let mut cx = Context::from_waker(std::task::Waker::noop());
        for _ in 0..1000 {
            let mut waiter = store.update_waiter();
            assert!(Pin::new(&mut waiter).poll(&mut cx).is_pending());
            assert!(Pin::new(&mut waiter).poll(&mut cx).is_pending());
        }
        assert_eq!(store.updates.wakers(), 0);
    }

    // A reader that waited for the lock while the publisher published does not take
    // that change for its own and wake the waiters again.
    #[test]
    fn blocked_reader_does_not_report_a_change() {
        let store = FrameStore::new(64 * 64, 64, 64);
        let mut frame = store.lock();
        let (acquired_tx, acquired) = std::sync::mpsc::channel();
        let (release, release_rx) = std::sync::mpsc::channel::<()>();
        let reader_store = store.clone();
        let reader = std::thread::spawn(move || {
            let frame = reader_store.lock();
            acquired_tx.send(()).unwrap();
            release_rx.recv().unwrap();
            drop(frame);
        });
        std::thread::sleep(Duration::from_millis(50)); // the reader blocks in lock()
        let mut tiles = DirtyTiles::with_size(64, 64);
        tiles.mark_row(0, 1);
        frame.update(&tiles, None);
        drop(frame);
        acquired.recv().unwrap();
        let waiter = store.update_waiter();
        release.send(()).unwrap();
        reader.join().unwrap();
        assert!(!waiter.is_done());
    }

    // The other side of that race: a change published right after a reader released the
    // lock is not the reader's either.
    #[test]
    fn a_change_wakes_the_waiters_once() {
        let store = FrameStore::new(64 * 64, 64, 64);
        let mut tiles = DirtyTiles::with_size(64, 64);
        tiles.mark_row(0, 1);
        let before = store.updates.value();
        let done = std::sync::atomic::AtomicBool::new(false);
        const CHANGES: u64 = 10_000;
        std::thread::scope(|scope| {
            for _ in 0..2 {
                scope.spawn(|| {
                    while !done.load(Ordering::Relaxed) {
                        drop(store.lock());
                    }
                });
            }
            for _ in 0..CHANGES {
                store.lock().update(&tiles, None);
            }
            done.store(true, Ordering::Relaxed);
        });
        assert_eq!(store.updates.value() - before, CHANGES);
    }

    // A client created while the screen is resized starts with the new size: with the old
    // one every later change would count as the whole screen.
    #[test]
    fn client_created_during_a_resize_has_the_new_size() {
        let store = FrameStore::new(128 * 128, 64, 64);
        let client = std::thread::scope(|scope| {
            // `resize` stores the size under this lock.
            let shared = lock(&store.shared);
            let creator = scope.spawn(|| store.create_client(None));
            std::thread::sleep(Duration::from_millis(50)); // it blocks on the lock
            store.size.store((128 << 32) | 128, Ordering::Release);
            drop(shared);
            creator.join().unwrap()
        });
        let shared = lock(&store.shared);
        let dirty = &shared.clients.iter().find(|c| c.id == client.id).unwrap().dirty;
        assert_eq!((dirty.width(), dirty.height()), (128, 128));
    }
}
