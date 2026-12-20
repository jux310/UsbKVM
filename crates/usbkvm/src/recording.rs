//! DisplayLink stream recordings (`USBKVM_DL_RECORD`), replayed with `--replay`.
//!
//! File format: per transfer, i64 time in 100 ns units since recording started, i32 length,
//! then the bytes (little-endian).
//!
//! Record: start the daemon with `USBKVM_DL_RECORD=/path/file` (and optionally
//! `USBKVM_DL_RECORD_SECONDS`) before the host attaches, so the decompression table is
//! captured. Recording must never slow down the USB receive loop: transfers go to a bounded
//! queue (48 MB) written by another thread, and recording stops instead of waiting when the
//! disk falls behind.

use std::collections::VecDeque;
use std::fs::File;
use std::io::{BufWriter, Write};
use std::path::Path;
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

const MAX_QUEUED_BYTES: usize = 48 * 1024 * 1024;

struct State {
    queue: VecDeque<Vec<u8>>,
    queued_bytes: usize,
    recording: bool,
}

pub struct Recorder {
    state: Mutex<State>,
    wake: Condvar,
    start: Instant,
    limit: Option<Duration>,
}

impl Recorder {
    /// `USBKVM_DL_RECORD` and `USBKVM_DL_RECORD_SECONDS`; None when not recording.
    pub fn from_env() -> std::io::Result<Option<Arc<Recorder>>> {
        let Some(path) = std::env::var_os("USBKVM_DL_RECORD").filter(|p| !p.is_empty()) else {
            return Ok(None);
        };
        let limit =
            std::env::var("USBKVM_DL_RECORD_SECONDS").ok().and_then(|s| s.parse::<i32>().ok()).filter(|s| *s > 0).map(|s| Duration::from_secs(s as u64));
        let recorder = Self::start(Path::new(&path), limit)?;
        println!("Recording DisplayLink stream to {}", Path::new(&path).display());
        Ok(Some(recorder))
    }

    pub fn start(path: &Path, limit: Option<Duration>) -> std::io::Result<Arc<Recorder>> {
        // The screen's contents: readable by the daemon's user only.
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create(true).truncate(true);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
        let file = BufWriter::with_capacity(1 << 20, options.open(path)?);
        let recorder = Arc::new(Recorder {
            state: Mutex::new(State { queue: VecDeque::new(), queued_bytes: 0, recording: true }),
            wake: Condvar::new(),
            start: Instant::now(),
            limit,
        });
        let writer = recorder.clone();
        std::thread::Builder::new().name("DL recorder".into()).spawn(move || writer.write_queue(file))?;
        Ok(recorder)
    }

    /// Queues one transfer; never blocks on the disk.
    pub fn record(&self, transfer: &[u8]) {
        let mut state = self.state.lock().unwrap();
        if !state.recording {
            return;
        }
        let elapsed = self.start.elapsed();
        if self.limit.is_some_and(|l| elapsed > l) {
            Self::stop(&mut state, &format!("time limit {:?} reached", self.limit.unwrap()));
        } else if state.queued_bytes + 12 + transfer.len() > MAX_QUEUED_BYTES {
            Self::stop(&mut state, "disk too slow, queue full");
        } else {
            let mut item = Vec::with_capacity(12 + transfer.len());
            item.extend_from_slice(&((elapsed.as_nanos() / 100) as i64).to_le_bytes());
            item.extend_from_slice(&(transfer.len() as i32).to_le_bytes());
            item.extend_from_slice(transfer);
            state.queued_bytes += item.len();
            state.queue.push_back(item);
        }
        drop(state);
        self.wake.notify_one();
    }

    fn stop(state: &mut State, reason: &str) {
        state.recording = false;
        println!("Recording stopped: {reason}");
    }

    /// Stops recording and lets the writer flush what is queued.
    pub fn finish(&self) {
        let mut state = self.state.lock().unwrap();
        if state.recording {
            Self::stop(&mut state, "finished");
        }
        drop(state);
        self.wake.notify_one();
    }

    fn write_queue(&self, mut file: BufWriter<File>) {
        loop {
            let mut idle = false;
            let item = {
                let mut state = self.state.lock().unwrap();
                if state.queue.is_empty() && state.recording {
                    state = self.wake.wait_timeout(state, Duration::from_secs(1)).unwrap().0;
                    idle = state.queue.is_empty();
                }
                if state.queue.is_empty() && !state.recording {
                    break;
                }
                let item = state.queue.pop_front();
                if let Some(item) = &item {
                    state.queued_bytes -= item.len();
                }
                item
            };

            let result = match item {
                Some(item) => file.write_all(&item),
                None if idle => file.flush(),
                None => Ok(()),
            };
            if let Err(e) = result {
                let mut state = self.state.lock().unwrap();
                Self::stop(&mut state, &format!("disk error: {e}"));
                state.queue.clear();
                state.queued_bytes = 0;
                break;
            }
        }
        let _ = file.flush();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn records_and_reads_back() {
        let dir = std::env::temp_dir().join(format!("usbkvm-rec-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("rec.bin");
        let recorder = Recorder::start(&path, None).unwrap();
        recorder.record(b"hello");
        recorder.record(b"");
        recorder.record(&[7u8; 1000]);
        recorder.finish();
        let mut data = Vec::new();
        for _ in 0..200 {
            data = std::fs::read(&path).unwrap();
            if data.len() == 3 * 12 + 1005 {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        // Read back with the decoder crate's reader, which the replay uses.
        let transfers: Vec<_> = displaylink::replay::transfers(&data).collect();
        assert_eq!(transfers.len(), 3);
        assert_eq!(transfers[0].data, b"hello");
        assert_eq!(transfers[1].data.len(), 0);
        assert_eq!(transfers[2].data.len(), 1000);
        assert!(transfers[0].ticks <= transfers[2].ticks);
        std::fs::remove_dir_all(dir).unwrap();
    }
}
