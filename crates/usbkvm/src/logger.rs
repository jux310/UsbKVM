//! Console logging and the statistics line.
//!
//! Debug lines go to stdout only while debug logging is on (`--debug`, toggled by SIGUSR1);
//! errors go to stderr. The `log` crate is routed here too, so the other crates can use
//! `log::debug!` and `log::error!`.

use std::alloc::{GlobalAlloc, Layout, System};
use std::fmt::Write as _;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use crate::backend::Statistics;

static DEBUG: AtomicBool = AtomicBool::new(false);
static STATISTICS: AtomicBool = AtomicBool::new(false);

pub fn debug_enabled() -> bool {
    DEBUG.load(Ordering::Relaxed)
}

pub fn set_debug(enabled: bool) {
    DEBUG.store(enabled, Ordering::Relaxed);
}

/// Toggles debug logging (SIGUSR1) and returns the new state.
pub fn toggle_debug() -> bool {
    !DEBUG.fetch_xor(true, Ordering::Relaxed)
}

pub fn statistics_enabled() -> bool {
    STATISTICS.load(Ordering::Relaxed)
}

pub fn set_statistics(enabled: bool) {
    STATISTICS.store(enabled, Ordering::Relaxed);
}

pub fn debug(message: impl FnOnce() -> String) {
    if debug_enabled() {
        println!("{}", message());
    }
}

pub fn error(message: &str) {
    eprintln!("{message}");
}

pub fn error_with(message: &str, error: &dyn std::fmt::Display) {
    eprintln!("{message}");
    eprintln!("{error}");
}

/// ESHUTDOWN errors are expected while the host is away; they are only logged in debug mode.
pub fn is_io_error_ignored(error: &std::io::Error) -> bool {
    !debug_enabled() && error.raw_os_error() == Some(108)
}

struct LogBridge;

impl log::Log for LogBridge {
    fn enabled(&self, metadata: &log::Metadata) -> bool {
        metadata.level() <= log::Level::Warn || debug_enabled()
    }

    fn log(&self, record: &log::Record) {
        if !self.enabled(record.metadata()) {
            return;
        }

        if record.level() <= log::Level::Warn {
            eprintln!("{}", record.args());
        } else {
            println!("{}", record.args());
        }
    }

    fn flush(&self) {}
}

/// Routes the `log` crate to this logger (idempotent).
pub fn install_log_bridge() {
    static BRIDGE: LogBridge = LogBridge;
    if log::set_logger(&BRIDGE).is_ok() {
        log::set_max_level(log::LevelFilter::Trace);
    }
}

/// Global allocator that counts allocated bytes, for the "Allocated" field of the statistics
/// line (total bytes allocated since start).
pub struct CountingAllocator;

static ALLOCATED: AtomicU64 = AtomicU64::new(0);

unsafe impl GlobalAlloc for CountingAllocator {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        ALLOCATED.fetch_add(layout.size() as u64, Ordering::Relaxed);
        unsafe { System.alloc(layout) }
    }

    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        ALLOCATED.fetch_add(layout.size() as u64, Ordering::Relaxed);
        unsafe { System.alloc_zeroed(layout) }
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        if new_size > layout.size() {
            ALLOCATED.fetch_add((new_size - layout.size()) as u64, Ordering::Relaxed);
        }
        unsafe { System.realloc(ptr, layout, new_size) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        unsafe { System.dealloc(ptr, layout) }
    }
}

pub fn total_allocated_bytes() -> u64 {
    ALLOCATED.load(Ordering::Relaxed)
}

/// `value` with `decimals` decimals, right-aligned to `width`.
fn pad(value: f64, width: usize, decimals: usize) -> String {
    format!("{value:>width$.decimals$}")
}

fn ms(ns: u64) -> f64 {
    ns as f64 / 1e6
}

fn delta(now: u64, last: u64) -> u64 {
    now.wrapping_sub(last)
}

/// The statistics line printed every second with `--statistics`.
pub fn format_statistics(stats: &Statistics, last: &Statistics, elapsed: Duration, total_allocated: u64) -> String {
    let secs = elapsed.as_secs_f64();
    let frames_copied = delta(stats.total_frames_copied, last.total_frames_copied) as f64;
    let video_frames = delta(stats.total_video_frames_encoded, last.total_video_frames_encoded) as f64;
    let latency_samples = delta(stats.total_video_latency_samples, last.total_video_latency_samples) as f64;
    let decode_time =
        (stats.dl_total_process_time as i128 - last.dl_total_process_time as i128) - (stats.dl_total_stall_time as i128 - last.dl_total_stall_time as i128);
    let decode_ms = decode_time as f64 / 1e6;
    let copy_ns = delta(stats.total_frame_copy_time, last.total_frame_copy_time);

    let mut line = String::with_capacity(640);
    let _ = write!(
        line,
        "DL data: {} kB ({} kB/s), ",
        stats.dl_total_received / 1000,
        pad((delta(stats.dl_total_received, last.dl_total_received) / 1000) as f64 / secs, 5, 0)
    );
    let _ = write!(line, "DL I/O: {}ms, ", pad(ms(delta(stats.dl_total_io_time, last.dl_total_io_time)) / frames_copied, 5, 1));
    let _ = write!(line, "DL decode: {}ms, ", pad(decode_ms / frames_copied, 5, 1));
    let _ = write!(line, "FPS: {}, ", pad(frames_copied / secs, 2, 0));
    let _ = write!(line, "Frame copy: {}ms, ", pad(ms(copy_ns) / frames_copied, 5, 1));
    let _ = write!(line, "Copy busy: {}%, ", pad(100.0 * (copy_ns as f64 / 1e9) / secs, 3, 0));
    let _ = write!(line, "Full copies: {}, ", delta(stats.total_full_diffs, last.total_full_diffs));
    let _ = write!(line, "Video FPS: {}, ", pad(video_frames / secs, 2, 0));
    let _ =
        write!(line, "Video encode: {}ms, ", pad(ms(delta(stats.total_video_frames_encode_time, last.total_video_frames_encode_time)) / video_frames, 5, 1));
    let _ = write!(line, "Allocated: {} kB, ", total_allocated / 1000);
    let _ = write!(line, "Transfers: {}/s, ", pad(delta(stats.dl_total_transfers, last.dl_total_transfers) as f64 / secs, 3, 0));
    let _ = write!(line, "DL busy: {}%, ", pad(100.0 * (decode_ms / 1000.0) / secs, 3, 0));
    let _ = write!(line, "DL workers: {}%, ", pad(100.0 * (delta(stats.dl_total_worker_time, last.dl_total_worker_time) as f64 / 1e9) / secs, 3, 0));
    let _ = write!(line, "Submit: {}ms/s, ", pad(ms(delta(stats.dl_total_submit_time, last.dl_total_submit_time)) / secs, 4, 1));
    let _ = write!(line, "Not ahead: {}/s, ", pad(delta(stats.dl_total_sequential_transfers, last.dl_total_sequential_transfers) as f64 / secs, 3, 0));
    let _ = write!(line, "Decoder stall: {}ms/s, ", pad(ms(delta(stats.dl_total_stall_time, last.dl_total_stall_time)) / secs, 4, 1));
    let _ = write!(line, "Sync wait: {}ms, ", pad(ms(delta(stats.total_publish_wait_time, last.total_publish_wait_time)) / frames_copied, 5, 1));
    let _ = write!(line, "At sync: {}, ", delta(stats.total_sync_publishes, last.total_sync_publishes));
    let _ = write!(line, "Sync timeouts: {}, ", delta(stats.total_sync_timeouts, last.total_sync_timeouts));
    let _ = write!(line, "Rects: {}/frame, ", pad(delta(stats.total_video_rects, last.total_video_rects) as f64 / video_frames.max(1.0), 4, 1));
    let _ = write!(line, "Video out: {} kB/s, ", pad((delta(stats.total_video_bytes, last.total_video_bytes) / 1000) as f64 / secs, 5, 0));
    let _ = write!(line, "Latency: {}ms", pad(ms(delta(stats.total_video_latency, last.total_video_latency)) / latency_samples, 5, 1));

    let h264_frames = delta(stats.total_h264_frames, last.total_h264_frames);
    if h264_frames != 0 {
        let frames = h264_frames as f64;
        let samples = (delta(stats.total_h264_latency_samples, last.total_h264_latency_samples) as f64).max(1.0);
        let _ = write!(line, ", H.264 FPS: {}, ", pad(frames / secs, 2, 0));
        let _ = write!(line, "H.264 encode: {}ms, ", pad(ms(delta(stats.total_h264_encode_time, last.total_h264_encode_time)) / frames, 5, 1));
        let _ = write!(line, "H.264 keyframes: {}, ", delta(stats.total_h264_key_frames, last.total_h264_key_frames));
        let _ = write!(line, "H.264 out: {} kB/s, ", pad((delta(stats.total_h264_bytes, last.total_h264_bytes) / 1000) as f64 / secs, 5, 0));
        let _ = write!(line, "H.264 latency: {}ms", pad(ms(delta(stats.total_h264_latency, last.total_h264_latency)) / samples, 5, 1));
    }

    line
}

/// Prints the statistics line about every second until the runtime stops. A line is only printed when more than a second passed
/// since the previous one.
pub fn spawn_statistics_logger(snapshot: impl Fn() -> Statistics + Send + 'static) {
    tokio::spawn(async move {
        let mut last = snapshot();
        let mut last_time = Instant::now();
        loop {
            tokio::time::sleep(Duration::from_millis(1000)).await;
            let now = Instant::now();
            let elapsed = now - last_time;
            if elapsed > Duration::from_millis(1000) {
                let stats = snapshot();
                println!("{}", format_statistics(&stats, &last, elapsed, total_allocated_bytes()));
                last = stats;
                last_time = now;
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn padding() {
        assert_eq!(pad(3.0, 5, 0), "    3");
        assert_eq!(pad(12.0, 5, 1), " 12.0");
        assert_eq!(pad(f64::NAN, 5, 1), "  NaN");
        assert_eq!(pad(123456.0, 2, 0), "123456");
    }

    #[test]
    fn statistics_line_format() {
        let last = Statistics::default();
        let stats = Statistics {
            dl_total_received: 5_000_000,
            dl_total_io_time: 30_000_000,
            dl_total_process_time: 200_000_000,
            dl_total_stall_time: 50_000_000,
            dl_total_transfers: 300,
            dl_total_worker_time: 400_000_000,
            dl_total_submit_time: 2_000_000,
            dl_total_sequential_transfers: 3,
            total_frames_copied: 30,
            total_full_diffs: 1,
            total_frame_copy_time: 60_000_000,
            total_publish_wait_time: 15_000_000,
            total_sync_publishes: 29,
            total_sync_timeouts: 1,
            total_video_frames_encoded: 20,
            total_video_frames_encode_time: 200_000_000,
            total_video_rects: 50,
            total_video_bytes: 2_000_000,
            total_video_latency: 400_000_000,
            total_video_latency_samples: 20,
            ..Default::default()
        };
        let line = format_statistics(&stats, &last, Duration::from_secs(1), 123_456_789);
        assert_eq!(
            line,
            "DL data: 5000 kB ( 5000 kB/s), DL I/O:   1.0ms, DL decode:   5.0ms, FPS: 30, \
             Frame copy:   2.0ms, Copy busy:   6%, Full copies: 1, Video FPS: 20, Video encode:  10.0ms, \
             Allocated: 123456 kB, Transfers: 300/s, DL busy:  15%, DL workers:  40%, Submit:  2.0ms/s, \
             Not ahead:   3/s, Decoder stall: 50.0ms/s, Sync wait:   0.5ms, At sync: 29, Sync timeouts: 1, \
             Rects:  2.5/frame, Video out:  2000 kB/s, Latency:  20.0ms"
        );

        let h264 = Statistics {
            total_h264_frames: 30,
            total_h264_key_frames: 1,
            total_h264_encode_time: 300_000_000,
            total_h264_bytes: 750_000,
            total_h264_latency: 600_000_000,
            total_h264_latency_samples: 30,
            ..stats
        };
        let line = format_statistics(&h264, &last, Duration::from_secs(1), 0);
        assert!(line.ends_with("Latency:  20.0ms, H.264 FPS: 30, H.264 encode:  10.0ms, H.264 keyframes: 1, H.264 out:   750 kB/s, H.264 latency:  20.0ms"));
    }

    #[test]
    fn idle_line_shows_nan() {
        let s = Statistics::default();
        let line = format_statistics(&s, &s, Duration::from_secs(1), 0);
        assert!(line.starts_with("DL data: 0 kB (    0 kB/s), DL I/O:   NaN ms".replace("NaN ms", "NaNms").as_str()));
        assert!(line.contains("FPS:  0, "));
        assert!(!line.contains("H.264"));
    }
}
