//! Running a [`Device`] on transfers, sequentially or with dldecode's
//! parallel decoder, under the lock the frame publisher shares.
//!
//! The contract with the publisher: each transfer is applied
//! while holding the device lock; at every frame sync the decoder lends the
//! locked device to [`Observer::frame_sync`] and goes on when it returns, so
//! the observer reads the frame exactly at the sync; after each transfer,
//! without the lock, it calls [`Observer::transfer_processed`].

use crate::device::{Device, Mode};
use crate::sync::{ends_with_frame_sync, only_frame_sync};
use dldecode::par::{Applied, Commit, MAX_CARRY, Op, Par, Sink, TableSlot};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Instant;

/// The device behind the lock the decoder and the publisher share.
pub struct SharedDevice(Mutex<Device>);

impl SharedDevice {
    pub fn new(device: Device) -> Arc<Self> {
        Arc::new(SharedDevice(Mutex::new(device)))
    }

    /// Locks the device. A panic while it was held does not poison it for
    /// the others (the device state is still consistent between commands).
    pub fn lock(&self) -> MutexGuard<'_, Device> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Unwraps the device once no decoder holds it.
    pub fn into_inner(self: Arc<Self>) -> Option<Device> {
        Arc::into_inner(self).map(|s| s.0.into_inner().unwrap_or_else(|e| e.into_inner()))
    }
}

/// How a transfer was applied, passed to [`Observer::transfer_processed`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct TransferInfo {
    /// The last command applied was a frame sync ([`ends_with_frame_sync`]), so the frame is
    /// complete.
    pub ends_with_sync: bool,
    /// The transfer (with any bytes carried into it) only held frame syncs
    /// ([`only_frame_sync`]) and applied no other mode: nothing changed on screen.
    pub only_sync: bool,
    /// Bytes received (the transfer, without carried bytes).
    pub bytes: usize,
    /// Decoded ahead by a parallel worker (false for sequential decoding and
    /// for transfers the commit thread had to process whole).
    pub ahead: bool,
    /// Time spent applying it while holding the lock ([`Observer::frame_sync`] included).
    pub apply_ns: u64,
    /// Parallel worker time spent on it (0 when sequential).
    pub decode_ns: u64,
}

/// What the publisher plugs into the decoder.
pub trait Observer: Send + Sync {
    /// On the decoding thread, holding the lock, right after a frame sync
    /// (register 0xff set non-zero). Decoding waits until it returns.
    fn frame_sync(&self, device: &mut Device) {
        let _ = device;
    }

    /// After each transfer has been applied, without the lock.
    fn transfer_processed(&self, info: TransferInfo) {
        let _ = info;
    }
}

/// An observer that does nothing (replays, tests).
pub struct NoObserver;

impl Observer for NoObserver {}

/// Processes `stream` like [`Device::process`], calling the observer at
/// every frame sync. Returns the bytes processed.
fn process_with_syncs(observer: &dyn Observer, device: &mut Device, stream: &[u8]) -> usize {
    let mut done = 0;
    loop {
        let step = device.process_until_sync(&stream[done..]);
        done += step.consumed;
        if !step.sync {
            return done;
        }
        observer.frame_sync(device);
    }
}

/// The two sync flags of [`TransferInfo`] for `stream`, of which `processed` bytes were
/// applied to a device that had `old_mode` before and has `mode` now.
fn sync_flags(stream: &[u8], processed: usize, old_mode: Mode, mode: Mode) -> (bool, bool) {
    // Only what was applied can end a frame: the data of an unfinished command may look like
    // a sync. All of it counts as drawing: an unfinished command may have drawn a part.
    (ends_with_frame_sync(&stream[..processed]), mode == old_mode && only_frame_sync(stream))
}

/// Sequential decoding on the receiving thread (no workers): bytes the last
/// command left unprocessed (also a whole transfer that holds only the start
/// of a command) are put in front of the next transfer, up to dldecode's
/// [`MAX_CARRY`] (64 KiB), like the parallel decoder.
pub struct SequentialDecoder {
    shared: Arc<SharedDevice>,
    observer: Arc<dyn Observer>,
    carry: Vec<u8>,
    joined: Vec<u8>,
    /// Transfers that left more than [`MAX_CARRY`] bytes (dropped).
    pub overflows: u64,
}

impl SequentialDecoder {
    pub fn new(shared: Arc<SharedDevice>, observer: Arc<dyn Observer>) -> Self {
        SequentialDecoder { shared, observer, carry: Vec::new(), joined: Vec::new(), overflows: 0 }
    }

    /// Bytes waiting for the next transfer.
    pub fn carried(&self) -> usize {
        self.carry.len()
    }

    /// The unfinished command waiting for the next transfer.
    pub fn carry(&self) -> Vec<u8> {
        self.carry.clone()
    }

    /// Drops the unfinished command: the host went away and will not send the rest.
    pub fn discard_carry(&mut self) {
        self.carry.clear();
    }

    /// Decodes one transfer (copying it once when bytes are carried). Empty transfers are
    /// ignored.
    pub fn submit(&mut self, transfer: &[u8]) {
        if transfer.is_empty() {
            return;
        }
        if self.carry.is_empty() {
            let stream = transfer;
            let processed = self.apply(stream, transfer.len());
            self.keep(stream, processed);
        } else {
            let mut joined = std::mem::take(&mut self.joined);
            joined.clear();
            joined.extend_from_slice(&self.carry);
            joined.extend_from_slice(transfer);
            self.carry.clear();
            let processed = self.apply(&joined, transfer.len());
            self.keep(&joined, processed);
            self.joined = joined;
        }
    }

    fn apply(&mut self, stream: &[u8], bytes: usize) -> usize {
        let start = Instant::now();
        let mut device = self.shared.lock();
        let old_mode = device.mode();
        let processed = process_with_syncs(&*self.observer, &mut device, stream);
        let mode = device.mode();
        drop(device);
        let apply_ns = start.elapsed().as_nanos() as u64;
        let (ends_with_sync, only_sync) = sync_flags(stream, processed, old_mode, mode);
        self.observer.transfer_processed(TransferInfo { ends_with_sync, only_sync, bytes, ahead: false, apply_ns, decode_ns: 0 });
        processed
    }

    fn keep(&mut self, stream: &[u8], processed: usize) {
        let rest = &stream[processed..];
        if rest.len() > MAX_CARRY {
            self.overflows += 1;
        } else {
            self.carry.extend_from_slice(rest);
        }
    }
}

/// Counters of a [`ParallelDecoder`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ParallelStats {
    /// Transfers a worker decoded ahead.
    pub ahead: u64,
    /// Transfers processed whole on the commit thread (no tables yet, new
    /// tables, carried fragment, unknown command).
    pub sequential: u64,
}

struct DeviceSink {
    shared: Arc<SharedDevice>,
    observer: Arc<dyn Observer>,
    stats: Arc<Mutex<ParallelStats>>,
}

impl Sink for DeviceSink {
    fn commit(&mut self, commit: Commit<'_>, applied: Applied) -> usize {
        let start = Instant::now();
        let observer = &*self.observer;
        let mut device = self.shared.lock();
        let old_mode = device.mode();
        let (stream, processed) = match commit {
            Commit::Ahead { data, ops, arena } => {
                for op in ops {
                    match *op {
                        Op::Pixels { dst, off, len } => device.write_pixels(dst, &arena[off..off + len]),
                        Op::Raw { off, len } => {
                            process_with_syncs(observer, &mut device, &data[off..off + len]);
                        }
                    }
                }
                (data, data.len())
            }
            Commit::Whole(stream) => (stream, process_with_syncs(observer, &mut device, stream)),
        };
        let mode = device.mode();
        drop(device);
        let apply_ns = start.elapsed().as_nanos() as u64;
        {
            let mut s = self.stats.lock().unwrap_or_else(|e| e.into_inner());
            if applied.ahead {
                s.ahead += 1;
            } else {
                s.sequential += 1;
            }
        }
        let (ends_with_sync, only_sync) = sync_flags(stream, processed, old_mode, mode);
        let Applied { ahead, bytes, decode_ns } = applied;
        observer.transfer_processed(TransferInfo { ends_with_sync, only_sync, bytes, ahead, apply_ns, decode_ns });
        processed
    }
}

/// Parallel decoding: `workers` threads decode
/// whole transfers ahead with dldecode (Comp16 into private buffers, Comp8
/// walked), one commit thread applies them in order under the device lock,
/// handing every other command (registers, fills, copies, table loads) and
/// every transfer that could not be decoded ahead to [`Device::process`].
/// The framebuffer ends up exactly as with [`SequentialDecoder`]. Fragments
/// of commands split across transfers are carried by dldecode with the same
/// rule as the sequential decoder.
pub struct ParallelDecoder {
    // Dropped first: applies everything pending and joins the threads.
    par: Option<Par>,
    shared: Arc<SharedDevice>,
    slot: Arc<TableSlot>,
    stats: Arc<Mutex<ParallelStats>>,
}

impl ParallelDecoder {
    /// Default worker count: at 1600x900 Windows sends 31-37
    /// MB/s while scrolling, which saturates 2 workers on the Pi Zero 2 W.
    pub const DEFAULT_WORKERS: usize = 3;

    pub fn new(shared: Arc<SharedDevice>, workers: usize, observer: Arc<dyn Observer>) -> Self {
        assert!(workers > 0);
        let slot: Arc<TableSlot> = Default::default();
        shared.lock().attach_table_slot(slot.clone());
        let stats: Arc<Mutex<ParallelStats>> = Default::default();
        let sink = DeviceSink { shared: shared.clone(), observer, stats: stats.clone() };
        let par = Par::with_sink(workers, slot.clone(), Box::new(sink));
        ParallelDecoder { par: Some(par), shared, slot, stats }
    }

    /// Queues a transfer (copied). Blocks only while twice as many transfers
    /// as workers (at least 4) wait to be applied. Empty transfers are ignored.
    pub fn submit(&mut self, transfer: &[u8]) {
        if transfer.is_empty() {
            return;
        }
        if let Some(par) = &self.par {
            par.submit(transfer);
        }
    }

    /// Waits until everything submitted has been applied.
    pub fn flush(&self) {
        if let Some(par) = &self.par {
            par.flush();
        }
    }

    /// Drops the unfinished command once everything submitted has been applied: the host
    /// went away and will not send the rest.
    pub fn discard_carry(&mut self) {
        if let Some(par) = &self.par {
            par.discard_carry();
        }
    }

    /// The unfinished command waiting for the next transfer, after [`Self::flush`].
    pub fn carry(&self) -> Vec<u8> {
        self.par.as_ref().map_or_else(Vec::new, |p| p.carry())
    }

    /// Its length.
    pub fn carried(&self) -> usize {
        self.carry().len()
    }

    pub fn stats(&self) -> ParallelStats {
        *self.stats.lock().unwrap_or_else(|e| e.into_inner())
    }
}

impl Drop for ParallelDecoder {
    fn drop(&mut self) {
        // Nothing more is submitted: after this no commit runs.
        drop(self.par.take());
        self.shared.lock().detach_table_slot(&self.slot);
    }
}
