//! The "image/mjpeg+rects" screen streams.
//!
//! Viewers that ask for the same encoder settings share one encode thread: each change
//! is encoded once and the same bytes go to all of them.
//!
//! Wire format, repeated: a 12-byte little-endian header (screen width, screen height,
//! rect x, rect y as u16, then the image length as u32) followed by the image
//! ([`crate::wire::rect_header`]). A viewer that is still sending the previous packet
//! when a new one is ready keeps at most one packet queued; the changes it skips are
//! remembered and included in the next packet it gets, so a slow viewer sees fewer,
//! larger updates but never a stale screen.

use crate::encoder::{EncoderSettings, FrameEncoder};
use crate::stats::{self, Counter};
use crate::store::FrameStore;
use crate::sync::{Signal, block_on_timeout, lock};
use crate::tiles::{DirtyTiles, Rect};
use crate::wire::{RECT_HEADER_SIZE, rect_header};
use std::collections::HashMap;
use std::future::Future;
use std::io;
use std::ops::Deref;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::task::{Context, Poll, Waker};
use std::time::{Duration, Instant};

const MAX_POOLED_BUFFERS: usize = 4;

type Pool = Mutex<Vec<Vec<u8>>>;

/// Encode groups (distinct JPEG settings) at a time.
pub const MAX_GROUPS: usize = 4;

/// The rect streams of one frame store. Cheap to clone.
#[derive(Clone)]
pub struct RectStreamHub {
    inner: Arc<HubInner>,
}

struct HubInner {
    store: Arc<FrameStore>,
    groups: Mutex<HashMap<EncoderSettings, Arc<Group>>>,
}

struct Group {
    settings: EncoderSettings,
    wake: Signal,
    stop: AtomicBool,
    sync: Mutex<GroupSync>,
    pool: Arc<Pool>,
}

struct GroupSync {
    subscribers: Vec<Subscriber>,
    next_id: u64,
    ended: bool,
}

struct Subscriber {
    id: u64,
    // The packet waiting to be taken; while it is there the viewer is not ready.
    slot: Option<RectPacket>,
    // A packet handed to a waiting `next`, not yet taken.
    handed: Option<RectPacket>,
    waiting: bool,
    waker: Option<Waker>,
    // Owned by the encode thread.
    needs_full: bool,
    missed: DirtyTiles,
}

impl Subscriber {
    fn is_ready(&self) -> bool {
        self.slot.is_none()
    }
}

impl RectStreamHub {
    pub fn new(store: Arc<FrameStore>) -> RectStreamHub {
        RectStreamHub { inner: Arc::new(HubInner { store, groups: Mutex::new(HashMap::new()) }) }
    }

    /// Joins (or starts) the encode group for these settings (normalized first). None when
    /// [`MAX_GROUPS`] other settings already have a group: each one is a thread and an
    /// encoder.
    pub fn subscribe(&self, settings: EncoderSettings) -> Option<RectSubscription> {
        let settings = settings.normalize();
        let mut groups = lock(&self.inner.groups);
        if groups.len() >= MAX_GROUPS && !groups.contains_key(&settings) {
            return None;
        }
        let group = groups
            .entry(settings)
            .or_insert_with(|| {
                let group = Arc::new(Group {
                    settings,
                    wake: Signal::default(),
                    stop: AtomicBool::new(false),
                    sync: Mutex::new(GroupSync { subscribers: Vec::new(), next_id: 1, ended: false }),
                    pool: Arc::new(Mutex::new(Vec::new())),
                });
                let (hub, g) = (self.inner.clone(), group.clone());
                std::thread::Builder::new().name("rect stream".into()).spawn(move || run(hub, g)).expect("spawn a rect stream thread");
                group
            })
            .clone();

        let id = {
            let mut sync = lock(&group.sync);
            let id = sync.next_id;
            sync.next_id += 1;
            sync.subscribers.push(Subscriber { id, slot: None, handed: None, waiting: false, waker: None, needs_full: true, missed: DirtyTiles::new() });
            id
        };
        drop(groups);
        group.wake.set();
        Some(RectSubscription { hub: self.inner.clone(), group, id })
    }

    /// Settings with a running encode group, for diagnostics.
    pub fn active_groups(&self) -> Vec<EncoderSettings> {
        lock(&self.inner.groups).keys().copied().collect()
    }
}

impl HubInner {
    fn remove_group(&self, group: &Arc<Group>) {
        let mut groups = lock(&self.groups);
        if groups.get(&group.settings).is_some_and(|g| Arc::ptr_eq(g, group)) {
            groups.remove(&group.settings);
        }
    }
}

/// One viewer of a rect stream. Leaves the group on drop (the last one stops it).
pub struct RectSubscription {
    hub: Arc<HubInner>,
    group: Arc<Group>,
    id: u64,
}

impl RectSubscription {
    pub fn settings(&self) -> EncoderSettings {
        self.group.settings
    }

    /// The next packet; `None` when the stream ended. Drop the packet once written.
    pub fn next(&self) -> RectNext<'_> {
        RectNext { subscription: self, registered: false }
    }

    /// Blocking [`next`](Self::next): `None` on timeout, `Some(None)` at the end.
    pub fn next_blocking(&self, timeout: Option<Duration>) -> Option<Option<RectPacket>> {
        block_on_timeout(self.next(), timeout)
    }
}

impl Drop for RectSubscription {
    fn drop(&mut self) {
        let mut groups = lock(&self.hub.groups);
        let remaining = {
            let mut sync = lock(&self.group.sync);
            if let Some(index) = sync.subscribers.iter().position(|s| s.id == self.id) {
                let mut subscriber = sync.subscribers.remove(index);
                if let Some(waker) = subscriber.waker.take() {
                    waker.wake();
                }
            }
            sync.subscribers.len()
        };
        if remaining == 0 {
            if groups.get(&self.group.settings).is_some_and(|g| Arc::ptr_eq(g, &self.group)) {
                groups.remove(&self.group.settings);
            }
            self.group.stop.store(true, Ordering::Release);
            self.group.wake.set();
        }
    }
}

/// Future of [`RectSubscription::next`].
pub struct RectNext<'a> {
    subscription: &'a RectSubscription,
    registered: bool,
}

impl Future for RectNext<'_> {
    type Output = Option<RectPacket>;

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<RectPacket>> {
        let group = &self.subscription.group;
        let id = self.subscription.id;
        let mut sync = lock(&group.sync);
        let ended = sync.ended;
        let Some(subscriber) = sync.subscribers.iter_mut().find(|s| s.id == id) else {
            return Poll::Ready(None);
        };

        if let Some(packet) = subscriber.handed.take() {
            subscriber.waiting = false;
            subscriber.waker = None;
            self.registered = false;
            return Poll::Ready(Some(packet));
        }

        if let Some(packet) = subscriber.slot.take() {
            subscriber.waiting = false;
            subscriber.waker = None;
            self.registered = false;
            drop(sync);
            group.wake.set(); // the viewer can take another packet
            return Poll::Ready(Some(packet));
        }

        if ended {
            return Poll::Ready(None);
        }

        subscriber.waiting = true;
        subscriber.waker = Some(cx.waker().clone());
        let first = !self.registered;
        self.registered = true;
        drop(sync);
        if first {
            group.wake.set();
        }
        Poll::Pending
    }
}

impl Drop for RectNext<'_> {
    fn drop(&mut self) {
        if self.registered {
            let mut sync = lock(&self.subscription.group.sync);
            if let Some(subscriber) = sync.subscribers.iter_mut().find(|s| s.id == self.subscription.id) {
                subscriber.waiting = false;
                subscriber.waker = None;
            }
        }
    }
}

/// One encoded update (one or more rects with their headers), shared by the viewers it
/// is sent to. Cheap to clone; `AsRef<[u8]>` gives the bytes to write (for example with
/// `bytes::Bytes::from_owner`).
#[derive(Clone)]
pub struct RectPacket(Arc<PacketInner>);

struct PacketInner {
    buffer: Vec<u8>,
    source_timestamp: Option<Instant>,
    pool: Weak<Pool>,
}

impl Drop for PacketInner {
    fn drop(&mut self) {
        if let Some(pool) = self.pool.upgrade() {
            let mut pool = lock(&pool);
            if pool.len() < MAX_POOLED_BUFFERS {
                let mut buffer = std::mem::take(&mut self.buffer);
                buffer.clear();
                pool.push(buffer);
            }
        }
    }
}

impl RectPacket {
    /// The bytes as sent: headers and images.
    pub fn bytes(&self) -> &[u8] {
        &self.0.buffer
    }

    /// When the oldest change in this packet was decoded, if known.
    pub fn source_timestamp(&self) -> Option<Instant> {
        self.0.source_timestamp
    }
}

impl AsRef<[u8]> for RectPacket {
    fn as_ref(&self) -> &[u8] {
        &self.0.buffer
    }
}

impl Deref for RectPacket {
    type Target = [u8];

    fn deref(&self) -> &[u8] {
        &self.0.buffer
    }
}

fn run(hub: Arc<HubInner>, group: Arc<Group>) {
    if let Err(e) = encode_loop(&hub, &group) {
        log::error!("Screen stream encoder error: {e}");
    }

    hub.remove_group(&group);
    let mut sync = lock(&group.sync);
    sync.ended = true;
    for subscriber in &mut sync.subscribers {
        subscriber.waiting = false;
        if let Some(waker) = subscriber.waker.take() {
            waker.wake();
        }
    }
}

fn has_ready_subscriber(group: &Group) -> bool {
    lock(&group.sync).subscribers.iter().any(Subscriber::is_ready)
}

fn encode_loop(hub: &HubInner, group: &Arc<Group>) -> io::Result<()> {
    let store = &hub.store;
    let mut encoder = group.settings.create_encoder()?;
    let wake_group = Arc::downgrade(group);
    let client = store.create_client(Some(Arc::new(move || {
        if let Some(group) = wake_group.upgrade() {
            group.wake.set();
        }
    })));

    let mut pending = DirtyTiles::new();
    let mut region = DirtyTiles::new();
    let mut rects: Vec<Rect> = Vec::new();
    let mut included: Vec<u64> = Vec::new();
    let mut pending_since: Option<Instant> = None;
    let mut staging: Vec<u16> = Vec::new();
    while !group.stop.load(Ordering::Acquire) {
        if !has_ready_subscriber(group) {
            group.wake.wait();
            continue;
        }

        let (screen_width, screen_height);
        {
            let frame = store.lock();
            screen_width = frame.width();
            screen_height = frame.height();
            let (taken, since) = client.take_updates(&frame, &mut pending);
            if let (true, Some(since)) = (taken, since)
                && pending_since.is_none_or(|p| since < p)
            {
                pending_since = Some(since);
            }

            region.reset(screen_width, screen_height);
            region.include(&pending);
            included.clear();
            for subscriber in lock(&group.sync).subscribers.iter().filter(|s| s.is_ready()) {
                included.push(subscriber.id);
                if subscriber.needs_full {
                    region.set_all();
                } else {
                    region.include(&subscriber.missed);
                }
            }

            region.to_rects(&mut rects);
            let staged: usize = rects.iter().map(Rect::area).sum();
            if staging.len() < staged {
                staging.resize(staged, 0);
            }

            // Copy out under the lock, encode after releasing it, so the publisher can
            // prepare the next frame while this one is encoded.
            let mut offset = 0;
            for rect in &rects {
                frame.copy_rect(*rect, &mut staging[offset..offset + rect.area()]);
                offset += rect.area();
            }
        }

        if rects.is_empty() {
            store.request_update();
            group.wake.wait();
            continue;
        }

        let encode_start = Instant::now();
        let packet = encode(group, encoder.as_mut(), &staging, &rects, screen_width, screen_height, pending_since)?;
        let now = Instant::now();
        stats::add(Counter::video_frames_encoded, 1);
        stats::add_duration(Counter::video_encode_ns, now - encode_start);
        stats::add(Counter::video_rects, rects.len() as u64);
        stats::add(Counter::video_bytes, packet.len() as u64);
        if let Some(since) = pending_since {
            stats::add_duration(Counter::video_latency_ns, now - since);
            stats::add(Counter::video_latency_samples, 1);
        }

        deliver(group, packet, &region, &included);
        pending.clear();
        pending_since = None;
    }

    drop(client);
    Ok(())
}

/// Encodes `rects` (packed one after the other in `staging`) into one packet.
fn encode(
    group: &Group,
    encoder: &mut dyn FrameEncoder,
    staging: &[u16],
    rects: &[Rect],
    screen_width: usize,
    screen_height: usize,
    source_timestamp: Option<Instant>,
) -> io::Result<RectPacket> {
    let capacity: usize = rects.iter().map(|r| RECT_HEADER_SIZE + encoder.max_encoded_len(r.width, r.height)).sum();
    let mut buffer = {
        let mut pool = lock(&group.pool);
        let mut found = None;
        while let Some(buffer) = pool.pop() {
            if buffer.capacity() >= capacity {
                found = Some(buffer);
                break;
            }
        }
        // Rarely touched beyond the encoded size, so most of it never becomes resident.
        found.unwrap_or_else(|| Vec::with_capacity(capacity))
    };

    let mut offset = 0;
    for rect in rects {
        let header_at = buffer.len();
        buffer.extend_from_slice(&[0; RECT_HEADER_SIZE]);
        let length = encoder.encode(&staging[offset..offset + rect.area()], rect.width, rect.height, rect.width, &mut buffer)?;
        offset += rect.area();
        buffer[header_at..header_at + RECT_HEADER_SIZE].copy_from_slice(&rect_header(screen_width, screen_height, rect.x, rect.y, length));
    }

    Ok(RectPacket(Arc::new(PacketInner { buffer, source_timestamp, pool: Arc::downgrade(&group.pool) })))
}

fn deliver(group: &Group, packet: RectPacket, region: &DirtyTiles, included: &[u64]) {
    let mut sync = lock(&group.sync);
    for subscriber in &mut sync.subscribers {
        let was_included = included.contains(&subscriber.id);
        // A subscriber that freed its slot during the encode gets the packet only if it owes
        // no tiles: after a resize it would otherwise draw a patch on a cleared canvas.
        if subscriber.is_ready() && (was_included || (!subscriber.needs_full && subscriber.missed.is_empty())) {
            if subscriber.waiting {
                subscriber.waiting = false;
                subscriber.handed = Some(packet.clone());
                if let Some(waker) = subscriber.waker.take() {
                    waker.wake();
                }
            } else {
                subscriber.slot = Some(packet.clone());
            }

            if was_included {
                subscriber.missed.clear();
                subscriber.needs_full = false;
            }
        } else {
            // Still sending: send these tiles again with its next packet.
            subscriber.missed.retarget(region.width(), region.height());
            subscriber.missed.include(region);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::jpeg::Decompressor;
    use crate::wire::parse_rects;

    fn draw(store: &FrameStore, x: usize, y: usize, w: usize, h: usize, color: u16) {
        let mut frame = store.lock();
        let width = frame.width();
        let mut tiles = DirtyTiles::with_size(frame.width(), frame.height());
        for row in y..y + h {
            frame.pixels_mut()[row * width + x..row * width + x + w].fill(color);
        }
        for tile_row in (y >> 5)..=((y + h - 1) >> 5) {
            tiles.mark_row(tile_row, crate::tiles::column_mask(x >> 5, (x + w - 1) >> 5));
        }
        frame.update(&tiles, Some(Instant::now()));
    }

    fn next(sub: &RectSubscription) -> RectPacket {
        sub.next_blocking(Some(Duration::from_secs(5))).expect("timeout").expect("ended")
    }

    #[test]
    fn first_packet_is_full_then_rects_and_shared_bytes() {
        let store = FrameStore::new(640 * 480, 640, 480);
        let hub = RectStreamHub::new(store.clone());
        let a = hub.subscribe(EncoderSettings::default()).unwrap();
        let first = next(&a);
        let records = parse_rects(first.bytes()).unwrap();
        assert_eq!(records.len(), 1);
        assert_eq!((records[0].screen_width, records[0].screen_height, records[0].x, records[0].y), (640, 480, 0, 0));
        let mut d = Decompressor::new().unwrap();
        let info = d.header(records[0].image).unwrap();
        assert_eq!((info.width, info.height), (640, 480));

        // A second viewer with the same settings joins the same group and gets a full frame.
        let b = hub.subscribe(EncoderSettings::default()).unwrap();
        assert_eq!(hub.active_groups().len(), 1);
        let full_b = next(&b);
        let r = parse_rects(full_b.bytes()).unwrap();
        assert_eq!((r.len(), r[0].x, r[0].y), (1, 0, 0));
        // `a` also got that full frame (it was ready); drain it.
        while a.next_blocking(Some(Duration::from_millis(100))).is_some() {}

        // A change goes to both as one rect with the same bytes (encoded once).
        draw(&store, 100, 70, 10, 10, 0xf800);
        let pa = next(&a);
        let pb = next(&b);
        assert_eq!(pa.bytes(), pb.bytes());
        assert!(Arc::ptr_eq(&pa.0, &pb.0));
        let r = parse_rects(pa.bytes()).unwrap();
        assert_eq!(r.len(), 1);
        assert_eq!((r[0].x, r[0].y), (96, 64));
        let info = d.header(r[0].image).unwrap();
        assert_eq!((info.width, info.height), (32, 32));
        assert!(pa.source_timestamp().is_some());

        drop(a);
        drop(b);
        // The group stops with its last viewer.
        assert!(hub.active_groups().is_empty());
    }

    #[test]
    fn slow_viewer_gets_missed_changes_later() {
        let store = FrameStore::new(640 * 480, 640, 480);
        let hub = RectStreamHub::new(store.clone());
        let fast = hub.subscribe(EncoderSettings::default()).unwrap();
        let slow = hub.subscribe(EncoderSettings::default()).unwrap();
        next(&fast);
        next(&slow);
        // Drain anything queued from the joins.
        while fast.next_blocking(Some(Duration::from_millis(100))).is_some() {}
        while slow.next_blocking(Some(Duration::from_millis(100))).is_some() {}

        // Slow does not read: its slot fills with the first change, the next ones are missed.
        draw(&store, 0, 0, 8, 8, 0x07e0);
        let p1 = next(&fast);
        assert_eq!(parse_rects(p1.bytes()).unwrap()[0].x, 0);
        draw(&store, 320, 320, 8, 8, 0x001f);
        let p2 = next(&fast);
        assert_eq!(parse_rects(p2.bytes()).unwrap()[0].x, 320);

        // Slow takes its slot (the first change), then gets the missed second one.
        let s1 = next(&slow);
        assert_eq!(s1.bytes(), p1.bytes());
        let s2 = next(&slow);
        let r = parse_rects(s2.bytes()).unwrap();
        assert!(r.iter().any(|q| q.x == 320 && q.y == 320), "{:?}", r.iter().map(|q| (q.x, q.y)).collect::<Vec<_>>());
    }

    #[test]
    fn a_viewer_freed_during_an_encode_gets_only_what_it_can_draw() {
        let subscriber = |id, needs_full, missed: DirtyTiles| Subscriber { id, slot: None, handed: None, waiting: false, waker: None, needs_full, missed };
        let mut owes = DirtyTiles::with_size(64, 64);
        owes.set_all();
        let group = Group {
            settings: EncoderSettings::default(),
            wake: Signal::default(),
            stop: AtomicBool::new(false),
            sync: Mutex::new(GroupSync {
                // 1 was in the encode; 2 (up to date), 3 (new) and 4 (owes tiles) freed
                // their slot while it ran.
                subscribers: vec![
                    subscriber(1, true, DirtyTiles::new()),
                    subscriber(2, false, DirtyTiles::new()),
                    subscriber(3, true, DirtyTiles::new()),
                    subscriber(4, false, owes),
                ],
                next_id: 5,
                ended: false,
            }),
            pool: Arc::new(Mutex::new(Vec::new())),
        };
        let packet = RectPacket(Arc::new(PacketInner { buffer: vec![1], source_timestamp: None, pool: Weak::new() }));
        let mut region = DirtyTiles::with_size(64, 64);
        region.mark_row(0, 1);
        deliver(&group, packet, &region, &[1]);
        let sync = lock(&group.sync);
        let got: Vec<bool> = sync.subscribers.iter().map(|s| s.slot.is_some()).collect();
        assert_eq!(got, [true, true, false, false]);
        assert!(!sync.subscribers[0].needs_full);
        // The ones left out keep what they are owed, plus these tiles.
        assert!(sync.subscribers[2].needs_full && !sync.subscribers[2].missed.is_empty());
        assert!(!sync.subscribers[3].missed.is_empty());
    }

    #[test]
    fn groups_per_settings_and_buffer_pool() {
        let store = FrameStore::new(256 * 256, 256, 256);
        let hub = RectStreamHub::new(store.clone());
        let a = hub.subscribe(EncoderSettings::default()).unwrap();
        let b = hub.subscribe(EncoderSettings { quality: 50, ..EncoderSettings::default() }).unwrap();
        // 4:4:0 from YUV normalizes to RGBX.
        let c = hub.subscribe(EncoderSettings { subsampling: crate::jpeg::Subsampling::S440, ..EncoderSettings::default() }).unwrap();
        assert_eq!(c.settings().input, crate::encoder::JpegInput::Rgbx);
        assert_eq!(hub.active_groups().len(), 3);
        for s in [&a, &b, &c] {
            next(s);
        }
        let pool = a.group.pool.clone();
        for i in 0..6 {
            draw(&store, i * 32, 0, 4, 4, i as u16);
            drop(next(&a));
        }
        // Released packets return their buffer (an encode in flight may hold it briefly).
        let start = Instant::now();
        while lock(&pool).is_empty() {
            assert!(start.elapsed() < Duration::from_secs(2), "no buffer returned to the pool");
            std::thread::sleep(Duration::from_millis(1));
        }
        drop((a, b, c));
        assert!(hub.active_groups().is_empty());
    }
}
