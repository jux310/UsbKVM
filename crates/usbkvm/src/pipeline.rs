//! The screen pipeline on the real crates, shared by the USB gadget and `--replay`:
//! DisplayLink transfers go to the `displaylink` decoder (sequential or parallel), the
//! `video` publisher copies the decoded frame into the frame store at the host's frame
//! syncs, and the encoders and stream hubs read the store. Implements [`Screen`],
//! [`Video`] and [`StatisticsSource`] (see "Video crate" in `ARCHITECTURE.md` for the
//! adapter wiring).

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use bytes::Bytes;
use displaylink::{Device, Edid, Observer, ParallelDecoder, SequentialDecoder, SharedDevice, TransferInfo};
use video::{ChunkMap, FrameSource, FrameStore, H264Hub, H264Options, Publisher, PublisherOptions, RectStreamHub, SourceLock, Written};

use crate::app::{MAX_SCREEN_HEIGHT, MAX_SCREEN_WIDTH};
use crate::backend::*;
use crate::cli::{OnOff, Options};
use crate::logger;
use crate::settings::EncoderSettings;

const MAX_PIXELS: usize = (MAX_SCREEN_WIDTH * MAX_SCREEN_HEIGHT) as usize;

/// The device as the publisher sees it (local type: both `Device` and `FrameSource` are
/// foreign here).
struct View<'a>(&'a mut Device);

impl FrameSource for View<'_> {
    fn frame16(&self) -> Option<video::Frame16<'_>> {
        let f = self.0.frame16()?;
        // The mode's width, read through the line stride; a width register that does not
        // fit the stride (0 or wider) publishes the whole stride instead.
        let stride = f.stride as usize;
        let width = if (16..=stride).contains(&(f.width as usize)) { f.width as usize } else { stride };
        let Some(pixels) = f.pixels() else {
            // The host put the plane at an odd byte address (Windows never has): nothing
            // can be published as RGB565 words, so say so once instead of a frozen screen.
            static LOGGED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
            if !LOGGED.swap(true, std::sync::atomic::Ordering::Relaxed) {
                logger::error(&format!("The host's RGB565 plane is at an odd address ({:#x}); the screen is not published", f.base));
            }
            return None;
        };
        Some(video::Frame16 { width, height: f.height as usize, stride, pixels, base_offset: f.base })
    }

    fn written(&self) -> Written<'_> {
        let d = self.0.dirty();
        if d.all() { Written::All } else { Written::Chunks(ChunkMap { bits: d.bits(), first_word: d.first_word(), end_word: d.end_word() }) }
    }

    fn clear_written(&mut self) {
        let d = self.0.dirty_mut();
        d.clear();
        d.set_all(false);
    }

    fn mark_all_written(&mut self) {
        self.0.dirty_mut().set_all(true);
    }
}

/// The decoder's device lock as the publisher's source.
pub struct DlLock(Arc<SharedDevice>);

impl SourceLock for DlLock {
    fn with_source(&self, f: &mut dyn FnMut(&mut dyn FrameSource)) {
        f(&mut View(&mut self.0.lock()))
    }
}

/// DisplayLink counters of the statistics line (nanoseconds).
#[derive(Default)]
pub struct DlCounters {
    pub received: AtomicU64,
    pub transfers: AtomicU64,
    /// Receive loop waiting for and resubmitting USB reads.
    pub io_ns: AtomicU64,
    /// Applying transfers under the device lock (stalls at syncs included).
    pub process_ns: AtomicU64,
    pub worker_ns: AtomicU64,
    /// Receive loop handing transfers to the parallel decoder.
    pub submit_ns: AtomicU64,
    pub sequential: AtomicU64,
}

fn add(counter: &AtomicU64, value: u64) {
    counter.fetch_add(value, Ordering::Relaxed);
}

/// Decode errors are logged at most every 5 s.
struct DecodeLog {
    last_check: Instant,
    last_error_log: Option<Instant>,
    errors: u64,
}

/// Plugs the publisher into the decoder.
struct PublishObserver {
    publisher: Arc<Publisher<DlLock>>,
    shared: Arc<SharedDevice>,
    counters: Arc<DlCounters>,
    parallel: bool,
    log: Mutex<DecodeLog>,
}

impl Observer for PublishObserver {
    fn frame_sync(&self, device: &mut Device) {
        self.publisher.on_frame_sync(&mut View(device));
    }

    fn transfer_processed(&self, info: TransferInfo) {
        self.publisher.on_transfer_processed(info.ends_with_sync, info.only_sync);
        add(&self.counters.process_ns, info.apply_ns);
        add(&self.counters.worker_ns, info.decode_ns);
        if self.parallel && !info.ahead {
            add(&self.counters.sequential, 1);
        }
        self.check_events();
    }
}

impl PublishObserver {
    /// About once a second (on the decoding thread, which just released the lock): logs
    /// what the device reported, decode errors in particular.
    fn check_events(&self) {
        let Ok(mut log) = self.log.try_lock() else {
            return;
        };
        let now = Instant::now();
        if now.duration_since(log.last_check) < Duration::from_secs(1) {
            return;
        }
        log.last_check = now;
        let events = self.shared.lock().take_events();
        if events.mode_changed || events.tables_loaded {
            logger::debug(|| {
                let mode = self.shared.lock().mode();
                format!(
                    "DisplayLink: mode {}x{} (16-bit plane at {:#x}, stride {}){}",
                    mode.width,
                    mode.height,
                    mode.base16,
                    mode.stride16,
                    if events.tables_loaded { ", decompression table loaded" } else { "" }
                )
            });
        }
        if events.unknown_table_header {
            logger::error("Unknown decompression table header");
        }
        if events.errors > 0 {
            log.errors += events.errors;
            if log.last_error_log.is_none_or(|t| now.duration_since(t) > Duration::from_secs(5)) {
                log.last_error_log = Some(now);
                let detail = events.last_error.map(|e| format!(": {e}")).unwrap_or_default();
                logger::error(&format!("Dropped a transfer that failed to decode ({} so far){detail}", log.errors));
            }
        }
    }
}

/// Sequential or parallel decoding (`--decode-workers`).
pub enum Decoder {
    Sequential(SequentialDecoder),
    Parallel(ParallelDecoder),
}

impl Decoder {
    /// Decodes (or queues) one transfer and counts it.
    pub fn submit(&mut self, transfer: &[u8], counters: &DlCounters) {
        add(&counters.received, transfer.len() as u64);
        add(&counters.transfers, 1);
        match self {
            Decoder::Sequential(d) => d.submit(transfer),
            Decoder::Parallel(d) => {
                let start = Instant::now();
                d.submit(transfer);
                add(&counters.submit_ns, start.elapsed().as_nanos() as u64);
            }
        }
    }

    /// Waits until every submitted transfer has been applied.
    pub fn flush(&self) {
        if let Decoder::Parallel(d) = self {
            d.flush();
        }
    }

    /// Drops the unfinished command waiting for the next transfer, once every submitted
    /// transfer has been applied: the host went away and will not send the rest.
    pub fn discard_carry(&mut self) {
        match self {
            Decoder::Sequential(d) => d.discard_carry(),
            Decoder::Parallel(d) => d.discard_carry(),
        }
    }

    /// The unfinished command waiting for the next transfer (after [`Self::flush`]).
    pub fn carry(&self) -> Vec<u8> {
        match self {
            Decoder::Sequential(d) => d.carry(),
            Decoder::Parallel(d) => d.carry(),
        }
    }
}

/// Decoder, publisher, frame store and stream hubs.
pub struct Pipeline {
    pub shared: Arc<SharedDevice>,
    pub store: Arc<FrameStore>,
    pub publisher: Arc<Publisher<DlLock>>,
    pub counters: Arc<DlCounters>,
    observer: Arc<PublishObserver>,
    workers: usize,
    rects: RectStreamHub,
    h264: H264Hub,
    video_totals: Mutex<video::stats::VideoStats>,
}

impl Pipeline {
    /// The device with today's EDID (`Edid::usbkvm`), the frame store (1920x1080 until the
    /// host sets a mode) and the encoder options from the command
    /// line.
    pub fn new(options: &Options) -> Arc<Pipeline> {
        let workers = options.decode_workers as usize;
        let shared = SharedDevice::new(Device::new(&Edid::usbkvm(), MAX_SCREEN_WIDTH as u16, MAX_SCREEN_HEIGHT as u16, MAX_PIXELS as u32));
        let store = FrameStore::new(MAX_PIXELS, MAX_SCREEN_WIDTH as usize, MAX_SCREEN_HEIGHT as usize);
        let publisher = Arc::new(Publisher::new(
            Arc::new(DlLock(shared.clone())),
            store.clone(),
            PublisherOptions { wait_for_frame_syncs: options.frame_sync == OnOff::On, ..Default::default() },
        ));
        let h264 = H264Hub::new(store.clone(), H264Options { bitrate: options.h264_bitrate, fps: options.h264_fps, ..Default::default() });
        let counters = Arc::new(DlCounters::default());
        let observer = Arc::new(PublishObserver {
            publisher: publisher.clone(),
            shared: shared.clone(),
            counters: counters.clone(),
            parallel: workers > 0,
            log: Mutex::new(DecodeLog { last_check: Instant::now(), last_error_log: None, errors: 0 }),
        });
        Arc::new(Pipeline {
            rects: RectStreamHub::new(store.clone()),
            h264,
            shared,
            store,
            publisher,
            counters,
            observer,
            workers,
            video_totals: Mutex::new(Default::default()),
        })
    }

    /// Publishes the framebuffer as if the host had just synced (after a restart in place).
    pub fn publish_now(&self) {
        self.publisher.on_frame_sync(&mut View(&mut self.shared.lock()));
        self.publisher.on_transfer_processed(true, false);
    }

    /// A decoder feeding this pipeline: parallel with `--decode-workers` > 0.
    pub fn decoder(&self) -> Decoder {
        if self.workers > 0 {
            println!("Decoding DisplayLink transfers on {} worker thread(s)", self.workers);
            Decoder::Parallel(ParallelDecoder::new(self.shared.clone(), self.workers, self.observer.clone()))
        } else {
            Decoder::Sequential(SequentialDecoder::new(self.shared.clone(), self.observer.clone()))
        }
    }

    /// First 16 hex digits of the SHA-256 of the whole device memory, in upper case: the
    /// decoder check after a replay (equal hashes mean an identical framebuffer).
    pub fn framebuffer_hash(&self) -> String {
        use sha2::{Digest, Sha256};
        let hash = Sha256::digest(self.shared.lock().framebuffer());
        hash.iter().take(8).map(|b| format!("{b:02X}")).collect()
    }
}

impl Screen for Pipeline {
    fn size(&self) -> (u32, u32) {
        let (w, h) = self.store.size();
        (w as u32, h as u32)
    }

    fn seq(&self) -> u32 {
        self.store.update_count()
    }

    fn with_frame(&self, f: &mut FrameVisitor<'_>) {
        let frame = self.store.lock();
        f(frame.pixels(), frame.width() as u32, frame.height() as u32, frame.update_count());
    }

    fn change_since(&self, since: u32, region: Option<Rect>) -> Change {
        let region = region.map(|r| (r.x as i64, r.y as i64, r.x as i64 + r.width as i64, r.y as i64 + r.height as i64));
        let c = self.store.changed_since(since, region);
        Change { seq: c.update_count, changed: c.changed, last_change: c.last_change.unwrap_or_else(Instant::now) }
    }

    fn changed_rects_since(&self, since: u32) -> Option<Vec<Rect>> {
        let tiles = self.store.changed_tiles_since(since)?;
        let mut rects = Vec::new();
        tiles.to_rects(&mut rects);
        Some(rects.iter().map(|r| Rect { x: r.x as u32, y: r.y as u32, width: r.width as u32, height: r.height as u32 }).collect())
    }

    fn wait_for_update(&self) -> BoxFuture<()> {
        Box::pin(self.store.update_waiter())
    }

    fn flush(&self) -> BoxFuture<()> {
        Box::pin(self.publisher.flush())
    }
}

impl Video for Pipeline {
    fn encode_rgbx_jpeg(&self, rgbx: &[u8], width: u32, height: u32, quality: u8) -> Vec<u8> {
        let (w, h) = (width as usize, height as usize);
        let mut out = Vec::new();
        let result =
            video::jpeg::Compressor::new(quality as i32, video::Subsampling::S444).and_then(|mut c| c.compress_rgbx(rgbx, w, w * 4, h, &mut out, None));
        if let Err(e) = result {
            logger::error_with("JPEG encode failed", &e);
            out.clear();
        }
        out
    }

    fn subscribe_rects(&self, settings: EncoderSettings) -> Option<PacketStream> {
        let subscription = self.rects.subscribe(settings)?;
        Some(Box::pin(futures_util::stream::unfold(subscription, |s| async move {
            let packet = s.next().await?;
            Some((Bytes::from_owner(packet), s))
        })))
    }

    fn h264_available(&self) -> bool {
        self.h264.is_available()
    }

    fn subscribe_h264(&self) -> PacketStream {
        let subscription = self.h264.subscribe();
        Box::pin(futures_util::stream::unfold(subscription, |s| async move {
            let packet = s.next().await?;
            Some((Bytes::from_owner(packet), s))
        }))
    }

    fn request_h264_keyframe(&self) {
        self.h264.request_key_frame();
    }
}

impl StatisticsSource for Pipeline {
    fn snapshot(&self) -> Statistics {
        let v = {
            let mut totals = self.video_totals.lock().unwrap_or_else(|e| e.into_inner());
            let new = video::stats::take();
            macro_rules! acc {
                ($($f:ident),*) => { $(totals.$f += new.$f;)* };
            }
            acc!(
                frames_copied,
                frame_copy_ns,
                publish_wait_ns,
                full_diffs,
                sync_timeouts,
                sync_publishes,
                decoder_stall_ns,
                partial_diffs_checked,
                partial_diff_mismatches,
                video_frames_encoded,
                video_encode_ns,
                video_rects,
                video_bytes,
                video_latency_ns,
                video_latency_samples,
                h264_frames,
                h264_key_frames,
                h264_encode_ns,
                h264_prepare_ns,
                h264_bytes,
                h264_latency_ns,
                h264_latency_samples
            );
            *totals
        };
        let c = &self.counters;
        let get = |a: &AtomicU64| a.load(Ordering::Relaxed);
        Statistics {
            dl_total_received: get(&c.received),
            dl_total_io_time: get(&c.io_ns),
            dl_total_process_time: get(&c.process_ns),
            dl_total_transfers: get(&c.transfers),
            dl_total_stall_time: v.decoder_stall_ns,
            dl_total_worker_time: get(&c.worker_ns),
            dl_total_submit_time: get(&c.submit_ns),
            dl_total_sequential_transfers: get(&c.sequential),
            total_frames_copied: v.frames_copied,
            total_full_diffs: v.full_diffs,
            total_frame_copy_time: v.frame_copy_ns,
            total_publish_wait_time: v.publish_wait_ns,
            total_sync_publishes: v.sync_publishes,
            total_sync_timeouts: v.sync_timeouts,
            total_video_frames_encoded: v.video_frames_encoded,
            total_video_frames_encode_time: v.video_encode_ns,
            total_video_rects: v.video_rects,
            total_video_bytes: v.video_bytes,
            total_video_latency: v.video_latency_ns,
            total_video_latency_samples: v.video_latency_samples,
            total_h264_frames: v.h264_frames,
            total_h264_key_frames: v.h264_key_frames,
            total_h264_encode_time: v.h264_encode_ns,
            total_h264_prepare_time: v.h264_prepare_ns,
            total_h264_bytes: v.h264_bytes,
            total_h264_latency: v.h264_latency_ns,
            total_h264_latency_samples: v.h264_latency_samples,
        }
    }
}

/// Feeds recorded transfers to the decoder (`--replay`).
pub struct DecoderSink {
    pub pipeline: Arc<Pipeline>,
    pub decoder: Decoder,
}

impl TransferSink for DecoderSink {
    fn process(&mut self, transfer: &[u8]) {
        self.decoder.submit(transfer, &self.pipeline.counters);
    }

    fn flush(&mut self) {
        self.decoder.flush();
    }

    fn pass_done(&mut self) -> Option<String> {
        self.decoder.flush();
        Some(format!("framebuffer SHA-256 {}", self.pipeline.framebuffer_hash()))
    }
}
