//! `--replay <recording>`: runs the whole server from a DisplayLink recording instead of USB,
//! without touching the gadget, so the web UI and the APIs can be tested end to end on any
//! port while the real daemon keeps serving the host.
//!
//! The transfers go through the real pipeline (`displaylink` decoder with
//! `--decode-workers`, `video` publisher, frame store, JPEG and VideoCore encoders), at
//! their recorded pace (`USBKVM_REPLAY_SPEED=max`: as fast as possible), looping at the
//! end unless `USBKVM_REPLAY_ONCE=1`. After the first pass it prints the framebuffer
//! hash (`Pipeline::framebuffer_hash`), which identifies the decoded framebuffer. HID reports go to a recorder
//! and the UDC is a fake that is always configured.

use displaylink::replay::transfers;
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};

use crate::app::Hooks;
use crate::backend::*;
use crate::cli::Options;
use crate::fake::{FakeHid, FakeUsb};
use crate::pipeline::{DecoderSink, Pipeline};

/// The recording, mapped: its pages are reclaimable page cache, so a large recording does
/// not count against the daemon's memory on the Pi.
pub type Recording = Arc<dyn AsRef<[u8]> + Send + Sync>;

struct Mapped(memmap2::Mmap);

impl AsRef<[u8]> for Mapped {
    fn as_ref(&self) -> &[u8] {
        &self.0
    }
}

pub fn platform(path: &Path, options: &Options) -> Result<Platform> {
    let file = std::fs::File::open(path).with_context(|| format!("Cannot read {}", path.display()))?;
    if file.metadata()?.len() < 12 {
        bail!("No transfers in {}", path.display());
    }
    // SAFETY: the file is only read; a recording truncated while mapped would fault, which
    // is acceptable for a test tool.
    let map = unsafe { memmap2::Mmap::map(&file) }.with_context(|| format!("Cannot read {}", path.display()))?;
    let data: Recording = Arc::new(Mapped(map));
    let count = transfers((*data).as_ref()).count();
    if count == 0 {
        bail!("No transfers in {}", path.display());
    }
    println!("Replaying {count} transfers from {}", path.display());

    let pipeline = Pipeline::new(options);
    let sink = Box::new(DecoderSink { decoder: pipeline.decoder(), pipeline: pipeline.clone() });
    Ok(Platform {
        screen: pipeline.clone(),
        video: pipeline.clone(),
        hid: Arc::new(FakeHid::new()),
        usb: Arc::new(FakeUsb::configured()),
        stats: pipeline,
        gadget: Box::new(ReplayGadget { data, count, sink: Some(sink) }),
    })
}

/// The replay "device": no ConfigFS, no FunctionFS.
pub struct ReplayGadget {
    data: Recording,
    count: usize,
    sink: Option<Box<dyn TransferSink>>,
}

impl Gadget for ReplayGadget {
    fn configure(&mut self) -> Result<()> {
        Ok(())
    }

    fn start(&mut self, hooks: Hooks) -> Result<GadgetLoops> {
        hooks.usb_state(UdcState::Configured);
        let mut sink = self.sink.take().context("the replay already started")?;
        let data = self.data.clone();
        let count = self.count;
        let realtime = std::env::var("USBKVM_REPLAY_SPEED").as_deref() != Ok("max");
        let once = std::env::var("USBKVM_REPLAY_ONCE").as_deref() == Ok("1");
        Ok(GadgetLoops {
            receive: Box::new(move |stop: StopToken| {
                let data = (*data).as_ref();
                let mut pass = 0u32;
                while !stop.is_stopped() {
                    let start = Instant::now();
                    let mut first = None;
                    let mut bytes = 0usize;
                    for t in transfers(data) {
                        let first = *first.get_or_insert(t.ticks);
                        if stop.is_stopped() {
                            return Ok(());
                        }
                        if realtime {
                            let due = Duration::from_nanos((t.ticks - first).max(0) as u64 * 100);
                            // Sleep in short steps so a stop is seen during long idle gaps.
                            loop {
                                let elapsed = start.elapsed();
                                if due <= elapsed || stop.is_stopped() {
                                    break;
                                }
                                std::thread::sleep((due - elapsed).min(Duration::from_millis(100)));
                            }
                        }
                        let transfer = t.data;
                        bytes += transfer.len();
                        hooks.record(transfer);
                        sink.process(transfer);
                    }
                    pass += 1;
                    if pass == 1 || crate::logger::debug_enabled() {
                        sink.flush();
                        let elapsed = start.elapsed();
                        let report = sink.pass_done();
                        println!(
                            "Replay pass {pass}: {} transfers, {:.1} MB in {:.2} s{}",
                            count,
                            bytes as f64 / 1e6,
                            elapsed.as_secs_f64(),
                            report.map(|r| format!(", {r}")).unwrap_or_default()
                        );
                    }
                    if once {
                        while !stop.is_stopped() {
                            std::thread::sleep(Duration::from_millis(50));
                        }
                        return Ok(());
                    }
                    if !realtime {
                        std::thread::sleep(Duration::from_millis(1));
                    }
                }
                Ok(())
            }),
            control: Box::new(|stop: StopToken| {
                while !stop.is_stopped() {
                    std::thread::sleep(Duration::from_millis(50));
                }
                Ok(())
            }),
        })
    }
}
