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

/// How long [`Recorder::finish`] waits for the disk: with the rest of a stop it stays below
/// the service's `TimeoutStopSec`.
const FINISH_TIMEOUT: Duration = Duration::from_secs(10);

struct State {
    queue: VecDeque<Vec<u8>>,
    /// In the queue and in the write under way.
    queued_bytes: usize,
    recording: bool,
    /// The writer is done: everything queued is in the file, or the disk failed.
    written: bool,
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
            state: Mutex::new(State { queue: VecDeque::new(), queued_bytes: 0, recording: true, written: false }),
            wake: Condvar::new(),
            start: Instant::now(),
            limit,
        });
        let writer = recorder.clone();
        std::thread::Builder::new().name("DL recorder".into()).spawn(move || writer.write(file))?;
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

    /// Stops recording and waits until what is queued is in the file (10 s at most), as the
    /// process exits next. Blocking.
    pub fn finish(&self) {
        self.finish_within(FINISH_TIMEOUT);
    }

    fn finish_within(&self, timeout: Duration) -> bool {
        let mut state = self.state.lock().unwrap();
        if state.recording {
            Self::stop(&mut state, "finished");
        }
        self.wake.notify_all();
        let (state, _) = self.wake.wait_timeout_while(state, timeout, |s| !s.written).unwrap();
        if !state.written {
            println!("The end of the recording is missing: the disk did not take the last {} kB or more in {timeout:?}", state.queued_bytes / 1000);
        }
        state.written
    }

    /// The writer thread.
    fn write(&self, mut file: BufWriter<File>) {
        let result = self.write_queue(&mut file).and_then(|()| file.flush());
        let mut state = self.state.lock().unwrap();
        if let Err(e) = result {
            Self::stop(&mut state, &format!("disk error: {e}"));
            state.queue.clear();
            state.queued_bytes = 0;
        }
        state.written = true;
        self.wake.notify_all();
    }

    /// Writes transfers until recording stops and the queue is empty.
    fn write_queue(&self, file: &mut BufWriter<File>) -> std::io::Result<()> {
        loop {
            let mut idle = false;
            let item = {
                let mut state = self.state.lock().unwrap();
                if state.queue.is_empty() && state.recording {
                    state = self.wake.wait_timeout(state, Duration::from_secs(1)).unwrap().0;
                    idle = state.queue.is_empty();
                }
                if state.queue.is_empty() && !state.recording {
                    return Ok(());
                }
                state.queue.pop_front()
            };

            match item {
                Some(item) => {
                    file.write_all(&item)?;
                    self.state.lock().unwrap().queued_bytes -= item.len();
                }
                None if idle => file.flush()?,
                None => {}
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(name: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("usbkvm-rec-{name}-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn records_and_reads_back() {
        let dir = temp_dir("read");
        let path = dir.join("rec.bin");
        let recorder = Recorder::start(&path, None).unwrap();
        recorder.record(b"hello");
        recorder.record(b"");
        // More than the writer's buffer, so that part of it is still queued at the end.
        for i in 0..16 {
            recorder.record(&[i; 1 << 20]);
        }
        recorder.finish();
        // Read back with the decoder crate's reader, which the replay uses.
        let data = std::fs::read(&path).unwrap();
        let transfers: Vec<_> = displaylink::replay::transfers(&data).collect();
        assert_eq!(transfers.len(), 18);
        assert_eq!(transfers[0].data, b"hello");
        assert_eq!(transfers[1].data.len(), 0);
        assert_eq!(transfers[17].data, [15; 1 << 20]);
        assert!(transfers[0].ticks <= transfers[17].ticks);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn a_disk_that_takes_nothing_does_not_hold_the_exit() {
        let dir = temp_dir("stuck");
        let path = dir.join("fifo");
        let name = std::ffi::CString::new(path.to_str().unwrap()).unwrap();
        // SAFETY: a valid path.
        assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o600) }, 0);
        // Nobody reads the pipe, which holds much less than this.
        let reader = File::options().read(true).write(true).open(&path).unwrap();
        let recorder = Recorder::start(&path, None).unwrap();
        recorder.record(&[1; 2 << 20]);
        assert!(!recorder.finish_within(Duration::from_millis(20)));
        // The pipe breaks: a disk error ends the writer and the wait.
        drop(reader);
        assert!(recorder.finish_within(Duration::from_secs(10)));
        std::fs::remove_dir_all(dir).unwrap();
    }
}
