//! Publisher tests with a synthetic frame source.

use super::*;
use crate::synthetic::SyntheticSource as Synth;
use std::thread;

fn xorshift(seed: &mut u32) -> u32 {
    *seed ^= *seed << 13;
    *seed ^= *seed >> 17;
    *seed ^= *seed << 5;
    *seed
}

fn screen_matches(synth: &Synth, published: &[u16]) -> bool {
    (0..synth.height).all(|y| (0..synth.width).all(|x| synth.pixel(x, y) == published[y * synth.width + x]))
}

// Partial diffs from random writes give the same picture and the same changed tiles as
// a full compare, for odd strides and base offsets.
#[test]
fn partial_diff_equals_full_diff() {
    for &(width, height, stride, base) in &[
        (640, 480, 640, 0),
        (100, 70, 100, 6),           // 200-byte lines: chunks cross rows
        (1366, 50, 1376, 4096 + 34), // padded stride, unaligned base
        (2100, 40, 2100, 128),       // 64-pixel tiles
        (333, 77, 340, 10),
    ] {
        let mut synth = Synth::new(width, height, stride, base);
        let mut published = vec![0u16; width * height];
        let mut reference = vec![0u16; width * height];
        let mut row_columns = Vec::new();
        let mut seed = 0xdead_beefu32;
        let mut partial = 0;
        for round in 0..60 {
            for _ in 0..(xorshift(&mut seed) % 6) {
                let x = xorshift(&mut seed) as usize % width;
                let y = xorshift(&mut seed) as usize % height;
                let w = 1 + xorshift(&mut seed) as usize % (width - x).min(90);
                let h = 1 + xorshift(&mut seed) as usize % (height - y).min(40);
                // Sometimes rewrite the same colour: written but unchanged.
                let color = if round % 5 == 0 { synth.pixel(x, y) } else { xorshift(&mut seed) as u16 };
                synth.fill(x, y, w, h, color);
            }

            let plane = synth.frame16().unwrap();
            let mut tiles = DirtyTiles::with_size(width, height);
            let result = copy_written(&plane, synth.written(), &mut published, &mut tiles, &mut row_columns, false);
            let mut full_tiles = DirtyTiles::with_size(width, height);
            let full_changed = copy_changed(plane.pixels, stride, &mut reference, width, height, &mut full_tiles);
            synth.clear_written();

            assert_eq!(published, reference, "{width}x{height} round {round}");
            assert_eq!(result.full, round == 0 || result.full);
            partial += usize::from(!result.full);
            assert_eq!(result.changed, full_changed);
            for row in 0..tiles.tile_rows() {
                assert_eq!(tiles.row(row), full_tiles.row(row), "{width}x{height} round {round} tile row {row}");
            }
            assert!(row_columns.iter().all(|&c| c == 0), "scratch left dirty");
        }
        assert!(partial > 30, "{width}x{height}: only {partial} partial diffs");
    }
}

#[test]
fn large_writes_fall_back_to_full_diff() {
    let mut synth = Synth::new(256, 256, 256, 0);
    let mut published = vec![0u16; 256 * 256];
    let mut rc = Vec::new();
    let plane = synth.frame16().unwrap();
    let mut tiles = DirtyTiles::with_size(256, 256);
    // Written::All (start) is a full diff.
    let r = copy_written(&plane, synth.written(), &mut published, &mut tiles, &mut rc, false);
    assert_eq!(r, CopyResult { changed: false, full: true });
    synth.clear_written();

    // More than half of the plane written: full diff.
    synth.fill(0, 0, 256, 130, 7);
    let plane = synth.frame16().unwrap();
    let mut tiles = DirtyTiles::with_size(256, 256);
    let r = copy_written(&plane, synth.written(), &mut published, &mut tiles, &mut rc, false);
    assert_eq!(r, CopyResult { changed: true, full: true });
    synth.clear_written();

    // Nothing written: nothing compared.
    let plane = synth.frame16().unwrap();
    let r = copy_written(&plane, synth.written(), &mut published, &mut tiles, &mut rc, false);
    assert_eq!(r, CopyResult { changed: false, full: false });

    // Forced.
    let r = copy_written(&plane, synth.written(), &mut published, &mut tiles, &mut rc, true);
    assert_eq!(r, CopyResult { changed: false, full: true });
}

struct Rig {
    source: Arc<Mutex<Synth>>,
    store: Arc<FrameStore>,
    publisher: Publisher<Mutex<Synth>>,
}

impl Rig {
    fn new(width: usize, height: usize, options: PublisherOptions) -> Rig {
        let source = Arc::new(Mutex::new(Synth::new(width, height, width, 0)));
        let store = FrameStore::new(1920 * 1080, 64, 64);
        let publisher = Publisher::new(source.clone(), store.clone(), options);
        Rig { source, store, publisher }
    }

    /// One decoder transfer: apply `f` under the lock, optionally ending with a sync.
    fn transfer(&self, sync: bool, f: impl FnOnce(&mut Synth)) {
        {
            let mut source = lock(&self.source);
            f(&mut source);
            if sync {
                self.publisher.on_frame_sync(&mut *source);
            }
        }
        self.publisher.on_transfer_processed(sync, false);
    }

    fn published(&self) -> (usize, usize, Vec<u16>) {
        let frame = self.store.lock();
        (frame.width(), frame.height(), frame.pixels().to_vec())
    }
}

fn options(wait_for_frame_syncs: bool) -> PublisherOptions {
    PublisherOptions { wait_for_frame_syncs, always_full_diff: false, check_partial_diffs: true }
}

#[test]
fn publishes_on_demand_only() {
    let rig = Rig::new(320, 200, options(true));
    rig.transfer(true, |s| s.fill(10, 10, 20, 20, 0x1234));
    thread::sleep(Duration::from_millis(50));
    // Nobody asked: the store still has its initial 64x64 screen.
    assert_eq!(rig.store.size(), (64, 64));

    let waiter = rig.store.update_waiter();
    assert!(waiter.wait_timeout(Duration::from_secs(2)));
    let (w, h, px) = rig.published();
    assert_eq!((w, h), (320, 200));
    assert!(screen_matches(&lock(&rig.source), &px));

    // A later change is published once asked for, as a partial diff.
    let before = rig.store.update_count();
    rig.transfer(true, |s| s.fill(300, 190, 20, 10, 0x4321));
    let waiter = rig.store.update_waiter();
    assert!(waiter.wait_timeout(Duration::from_secs(2)));
    assert_eq!(rig.store.update_count(), before.wrapping_add(1));
    let change = rig.store.changed_since(before, Some((288, 160, 320, 200)));
    assert!(change.changed);
    assert!(!rig.store.changed_since(before, Some((0, 0, 200, 100))).changed);
    let (_, _, px) = rig.published();
    assert!(screen_matches(&lock(&rig.source), &px));
    assert_eq!(rig.publisher.partial_diff_checks().1, 0);
}

#[test]
fn only_frame_sync_transfers_do_not_mark_dirty() {
    let rig = Rig::new(128, 128, options(true));
    rig.transfer(true, |s| s.fill(0, 0, 8, 8, 1));
    assert!(rig.publisher.flush().wait_timeout(Duration::from_secs(2)));
    let count = rig.store.update_count();
    // A sync-only transfer: not dirty, so a flush completes at once and nothing is diffed.
    {
        let mut s = lock(&rig.source);
        rig.publisher.on_frame_sync(&mut *s);
    }
    rig.publisher.on_transfer_processed(true, true);
    let flush = rig.publisher.flush();
    assert!(flush.wait_timeout(Duration::ZERO));
    rig.store.request_update();
    thread::sleep(Duration::from_millis(30));
    assert_eq!(rig.store.update_count(), count);
}

#[test]
fn flush_publishes_without_viewers() {
    let rig = Rig::new(200, 100, options(false));
    rig.transfer(false, |s| s.fill(5, 5, 50, 50, 0xabcd));
    let flush = rig.publisher.flush();
    assert!(crate::sync::block_on_timeout(flush, Some(Duration::from_secs(2))).is_some());
    let (_, _, px) = rig.published();
    assert!(screen_matches(&lock(&rig.source), &px));
}

#[test]
fn invalid_frame_marks_everything_written() {
    let rig = Rig::new(100, 100, options(false));
    rig.transfer(false, |s| {
        s.valid = false;
        s.all = false;
    });
    assert!(rig.publisher.flush().wait_timeout(Duration::from_secs(2)));
    assert!(lock(&rig.source).all);
    assert_eq!(rig.store.size(), (64, 64));
}

#[test]
fn resize_then_partial() {
    let rig = Rig::new(300, 200, options(false));
    rig.transfer(false, |s| s.fill(0, 0, 300, 200, 9));
    assert!(rig.publisher.flush().wait_timeout(Duration::from_secs(2)));
    // New mode without Written::All from the source: the publisher still compares all.
    rig.transfer(false, |s| {
        s.width = 200;
        s.height = 150;
        s.stride = 200;
        s.fill(0, 0, 1, 1, 3);
    });
    assert!(rig.publisher.flush().wait_timeout(Duration::from_secs(2)));
    let (w, h, px) = rig.published();
    assert_eq!((w, h), (200, 150));
    assert!(screen_matches(&lock(&rig.source), &px));
}

#[test]
fn partial_diff_check_catches_unmarked_writes() {
    let rig = Rig::new(128, 128, options(false));
    rig.transfer(false, |s| s.fill(0, 0, 4, 4, 1));
    assert!(rig.publisher.flush().wait_timeout(Duration::from_secs(2)));
    rig.transfer(false, |s| {
        s.fill(0, 0, 4, 4, 2);
        s.poke(100, 100, 0xffff);
    });
    assert!(rig.publisher.flush().wait_timeout(Duration::from_secs(2)));
    assert_eq!(rig.publisher.partial_diff_checks().1, 1);
    let (_, _, px) = rig.published();
    assert!(screen_matches(&lock(&rig.source), &px));
}

// Each frame is drawn in two transfers (top, then bottom with a sync). With frame syncs
// the published screen is never half old, half new.
#[test]
fn waits_for_frame_sync() {
    let rig = Arc::new(Rig::new(256, 128, options(true)));
    let before = stats::totals().sync_publishes;
    let done = Arc::new(AtomicBool::new(false));
    let checker = {
        let (rig, done) = (rig.clone(), done.clone());
        thread::spawn(move || {
            let mut torn = Vec::new();
            let mut seen = 0;
            while !done.load(Ordering::Acquire) {
                let waiter = rig.store.update_waiter();
                if !waiter.wait_timeout(Duration::from_millis(200)) {
                    continue;
                }
                let frame = rig.store.lock();
                if frame.width() != 256 {
                    continue;
                }
                let px = frame.pixels();
                let (top, bottom) = (px[0], px[127 * 256]);
                // Frames 0-9 run before the sync rate is known.
                if top >= 10 {
                    seen += 1;
                    if top != bottom {
                        torn.push(top);
                    }
                }
            }
            (seen, torn)
        })
    };

    // Frames whose second half came after the idle time, because a loaded machine overslept:
    // the publisher rightly shows them half drawn.
    let mut late = Vec::new();
    for k in 1..=80u16 {
        let start = Instant::now();
        rig.transfer(false, |s| s.fill(0, 0, 256, 64, k));
        thread::sleep(Duration::from_millis(4));
        rig.transfer(true, |s| {
            s.fill(0, 64, 256, 64, k);
            if start.elapsed() >= Duration::from_nanos(IDLE_TIME) {
                late.push(k);
            }
        });
        thread::sleep(Duration::from_millis(4));
    }
    done.store(true, Ordering::Release);
    let (seen, torn) = checker.join().unwrap();
    let torn = torn.iter().filter(|k| !late.contains(k)).count();
    assert!(seen > 10, "only {seen} frames published");
    // A tiny window remains: a transfer applied but not yet reported when the
    // publisher takes the lock.
    assert!(torn <= 2, "{torn} torn frames of {seen}");
    assert!(stats::totals().sync_publishes > before);
}

// When the host goes quiet in the middle of a frame, the publisher publishes after the
// 8 ms idle time instead of waiting for the sync timeout.
#[test]
fn publishes_when_host_goes_idle() {
    let rig = Rig::new(128, 64, options(true));
    // Syncs every 40 ms: the sync timeout is 65 ms.
    for k in 1..=6u16 {
        rig.transfer(true, |s| s.fill(0, 0, 128, 64, k));
        thread::sleep(Duration::from_millis(40));
    }
    let waiter = rig.store.update_waiter();
    assert!(waiter.wait_timeout(Duration::from_secs(1)));
    thread::sleep(Duration::from_millis(20));

    rig.transfer(false, |s| s.fill(0, 0, 8, 8, 99));
    let start = Instant::now();
    let waiter = rig.store.update_waiter();
    assert!(waiter.wait_timeout(Duration::from_secs(1)));
    let elapsed = start.elapsed();
    assert!(elapsed < Duration::from_millis(50), "published after {elapsed:?}");
    assert_eq!(rig.published().2[0], 99);
}

// An encoder holding the frame lock never blocks the decoder: the publisher takes the
// frame lock before the source mutex.
#[test]
fn frame_lock_does_not_block_decoder() {
    let rig = Arc::new(Rig::new(128, 64, options(true)));
    rig.transfer(true, |s| s.fill(0, 0, 8, 8, 1));
    assert!(rig.publisher.flush().wait_timeout(Duration::from_secs(2)));

    let frame = rig.store.lock();
    let decoder = {
        let rig = rig.clone();
        thread::spawn(move || {
            for k in 0..50u16 {
                rig.transfer(k % 2 == 1, |s| s.fill(0, 0, 8, 8, k));
                rig.store.request_update();
            }
        })
    };
    let start = Instant::now();
    while !decoder.is_finished() {
        assert!(start.elapsed() < Duration::from_secs(2), "decoder blocked by the frame lock");
        thread::sleep(Duration::from_millis(1));
    }
    drop(frame);
    decoder.join().unwrap();
    assert!(rig.publisher.flush().wait_timeout(Duration::from_secs(2)));
    assert_eq!(rig.published().2[0], 49);
}

// The decoder waits at most 200 ms at a sync when the publisher does not start.
#[test]
fn decoder_stall_is_bounded() {
    let rig = Rig::new(64, 64, options(true));
    // Pretend the publisher is waiting but never claims.
    lock(&rig.publisher.inner.handoff).waiting = true;
    rig.publisher.inner.waiting_for_sync.store(true, Ordering::Release);
    let start = Instant::now();
    {
        let mut s = lock(&rig.source);
        rig.publisher.on_frame_sync(&mut *s);
    }
    let elapsed = start.elapsed();
    assert!(elapsed >= Duration::from_millis(190) && elapsed < Duration::from_secs(1), "{elapsed:?}");
    let mut h = lock(&rig.publisher.inner.handoff);
    assert!(h.offered.is_none());
    h.waiting = false;
    rig.publisher.inner.waiting_for_sync.store(false, Ordering::Release);
}
