//! Replays a recording (`USBKVM_DL_RECORD` format, see `displaylink::replay`)
//! through the device and prints the decode speed and the framebuffer
//! SHA-256: the first 16 hex digits of the
//! hash of the whole device memory (16 MiB plus 4096 bytes of slack).
//!
//! Usage: replay FILE [ITERATIONS] [WORKERS]
//! WORKERS 0 decodes sequentially (carrying split commands across transfers), more
//! uses the parallel decoder; default: both, sequential then 3 workers.

use displaylink::{Device, Edid, NoObserver, ParallelDecoder, SequentialDecoder, SharedDevice, replay};
use sha2::{Digest, Sha256};
use std::sync::Arc;
use std::time::{Duration, Instant};

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let path = args.get(1).expect("usage: replay FILE [ITERATIONS] [WORKERS]");
    let iterations: usize = args.get(2).and_then(|s| s.parse().ok()).unwrap_or(3);
    let modes: Vec<usize> = match args.get(3).and_then(|s| s.parse().ok()) {
        Some(w) => vec![w],
        None => vec![0, ParallelDecoder::DEFAULT_WORKERS],
    };
    // Mapped, not read: the page cache is reclaimable, so a large recording
    // does not squeeze the daemon's memory on the Pi.
    let file = std::fs::File::open(path).expect("open recording");
    let data = unsafe { memmap2::Mmap::map(&file).expect("map recording") };
    let transfers: Vec<_> = replay::transfers(&data).collect();
    assert!(!transfers.is_empty(), "no transfers in {path}");
    let total: usize = transfers.iter().map(|t| t.data.len()).sum();
    let seconds = (transfers.last().unwrap().ticks - transfers[0].ticks) as f64 / 1e7;
    println!("{path}: {} transfers, {:.1} MB, {:.1} s recorded ({:.1} MB/s)", transfers.len(), total as f64 / 1e6, seconds, total as f64 / 1e6 / seconds);
    for &workers in &modes {
        println!("{}", if workers > 0 { format!("parallel decoding, {workers} worker(s)") } else { "sequential decoding".into() });
        for iter in 0..iterations {
            let shared = SharedDevice::new(Device::new(&Edid::usbkvm(), 1920, 1080, 1920 * 1080));
            let observer = Arc::new(NoObserver);
            let mut extra = String::new();
            let wall: Duration = if workers > 0 {
                let start = Instant::now();
                let mut par = ParallelDecoder::new(shared.clone(), workers, observer);
                for t in &transfers {
                    par.submit(t.data);
                }
                par.flush();
                let wall = start.elapsed();
                let s = par.stats();
                extra = format!(", {} transfers decoded ahead, {} sequentially", s.ahead, s.sequential);
                wall
            } else {
                let mut dec = SequentialDecoder::new(shared.clone(), observer);
                let start = Instant::now();
                for t in &transfers {
                    dec.submit(t.data);
                }
                start.elapsed()
            };
            let device = shared.into_inner().expect("decoder still holds the device");
            let events = device.events_snapshot();
            let hash = Sha256::digest(device.framebuffer());
            let hex: String = hash.iter().take(8).map(|b| format!("{b:02X}")).collect();
            let ms = wall.as_secs_f64() * 1000.0;
            println!(
                "iter {}: decode {:.0} ms ({:.1} MB/s, {:.1}% of recorded time){extra}, {} frame syncs, {} errors, framebuffer sha256 {hex}",
                iter + 1,
                ms,
                total as f64 / 1e3 / ms,
                100.0 * ms / 1000.0 / seconds,
                events.frame_syncs,
                events.errors,
            );
        }
    }
}
