//! Running a [`Device`] on transfers, sequentially or with dldecode's
//! parallel decoder, under the lock the frame publisher shares.
//!
//! The contract with the publisher: each transfer is applied
//! while holding the device lock; at every frame sync the decoder calls
//! [`Observer::frame_sync`] with the lock held (the observer may wait on
//! [`SharedDevice::condvar`], which releases it, to read the frame exactly at
//! the sync); after each transfer, without the lock, it calls
//! [`Observer::transfer_processed`].

use crate::device::Device;
use crate::sync::{ends_with_frame_sync, only_frame_sync};
use dldecode::par::{Applied, Commit, MAX_CARRY, Op, Par, Sink, TableSlot};
use std::sync::mpsc;
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::Instant;

/// The device behind the lock the decoder and the publisher share.
pub struct SharedDevice {
    device: Mutex<Device>,
    cond: Condvar,
}

impl SharedDevice {
    pub fn new(device: Device) -> Arc<Self> {
        Arc::new(SharedDevice { device: Mutex::new(device), cond: Condvar::new() })
    }

    /// Locks the device. A panic while it was held does not poison it for
    /// the others (the device state is still consistent between commands).
    pub fn lock(&self) -> MutexGuard<'_, Device> {
        self.device.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// For waiting with the device guard (releases the lock while waiting).
    pub fn condvar(&self) -> &Condvar {
        &self.cond
    }

    /// Unwraps the device once no decoder holds it.
    pub fn into_inner(self: Arc<Self>) -> Option<Device> {
        Arc::into_inner(self).map(|s| s.device.into_inner().unwrap_or_else(|e| e.into_inner()))
    }
}

/// How a transfer was applied, passed to [`Observer::transfer_processed`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct TransferInfo {
    /// The transfer ended with a frame sync ([`ends_with_frame_sync`]), so the frame is complete.
    pub ends_with_sync: bool,
    /// The transfer only carried frame syncs ([`only_frame_sync`]): no pixels changed.
    pub only_sync: bool,
    /// Bytes received (the transfer, without carried bytes).
    pub bytes: usize,
    /// Decoded ahead by a parallel worker (false for sequential decoding and
    /// for transfers the commit thread had to process whole).
    pub ahead: bool,
    /// Time spent applying it while holding the lock (including any wait in
    /// [`Observer::frame_sync`]).
    pub apply_ns: u64,
    /// Parallel worker time spent on it (0 when sequential).
    pub decode_ns: u64,
}

/// What the publisher plugs into the decoder.
pub trait Observer: Send + Sync {
    /// On the decoding thread, holding the lock, right after a frame sync
    /// (register 0xff set non-zero). May wait on `shared.condvar()` with the
    /// guard; must return it.
    fn frame_sync<'a>(&self, shared: &'a SharedDevice, device: MutexGuard<'a, Device>) -> MutexGuard<'a, Device> {
        let _ = shared;
        device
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
/// every frame sync. Returns the bytes processed and the guard.
fn process_with_syncs<'a>(
    shared: &'a SharedDevice,
    observer: &dyn Observer,
    mut device: MutexGuard<'a, Device>,
    stream: &[u8],
) -> (usize, MutexGuard<'a, Device>) {
    let mut done = 0;
    loop {
        let step = device.process_until_sync(&stream[done..]);
        done += step.consumed;
        if !step.sync {
            return (done, device);
        }
        device = observer.frame_sync(shared, device);
    }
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

    /// Decodes one transfer (copying it once when bytes are carried).
    pub fn submit(&mut self, transfer: &[u8]) {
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
        let device = self.shared.lock();
        let (processed, device) = process_with_syncs(&self.shared, &*self.observer, device, stream);
        drop(device);
        let apply_ns = start.elapsed().as_nanos() as u64;
        let applied = &stream[..if processed > 0 { processed } else { stream.len() }];
        self.observer.transfer_processed(TransferInfo {
            ends_with_sync: ends_with_frame_sync(applied),
            only_sync: only_frame_sync(applied),
            bytes,
            ahead: false,
            apply_ns,
            decode_ns: 0,
        });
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
    flags: mpsc::Receiver<(bool, bool, usize)>,
    stats: Arc<Mutex<ParallelStats>>,
}

impl Sink for DeviceSink {
    fn commit(&mut self, commit: Commit<'_>, applied: Applied) -> usize {
        let start = Instant::now();
        let shared = &*self.shared;
        let observer = &*self.observer;
        let mut device = shared.lock();
        let used = match commit {
            Commit::Ahead { data, ops, arena } => {
                for op in ops {
                    match *op {
                        Op::Pixels { dst, off, len } => device.write_pixels(dst, &arena[off..off + len]),
                        Op::Raw { off, len } => device = process_with_syncs(shared, observer, device, &data[off..off + len]).1,
                    }
                }
                data.len()
            }
            Commit::Whole(stream) => {
                let (used, d) = process_with_syncs(shared, observer, device, stream);
                device = d;
                used
            }
        };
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
        let (ends_with_sync, only_sync, bytes) = self.flags.try_recv().unwrap_or_default();
        observer.transfer_processed(TransferInfo { ends_with_sync, only_sync, bytes, ahead: applied.ahead, apply_ns, decode_ns: applied.decode_ns });
        used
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
    flags: mpsc::Sender<(bool, bool, usize)>,
    stats: Arc<Mutex<ParallelStats>>,
    /// The previous transfer ended on a frame sync, so nothing of it is carried into the
    /// next one: only then can a transfer of syncs and zeros be called sync-only (zeros
    /// may otherwise end a carried pixel write).
    previous_ended_with_sync: bool,
}

impl ParallelDecoder {
    /// Default worker count: at 1600x900 Windows sends 31-37
    /// MB/s while scrolling, which saturates 2 workers on the Pi Zero 2 W.
    pub const DEFAULT_WORKERS: usize = 3;

    pub fn new(shared: Arc<SharedDevice>, workers: usize, observer: Arc<dyn Observer>) -> Self {
        assert!(workers > 0);
        let slot: Arc<TableSlot> = Default::default();
        shared.lock().attach_table_slot(slot.clone());
        let (tx, rx) = mpsc::channel();
        let stats: Arc<Mutex<ParallelStats>> = Default::default();
        let sink = DeviceSink { shared: shared.clone(), observer, flags: rx, stats: stats.clone() };
        let par = Par::with_sink(workers, slot.clone(), Box::new(sink));
        ParallelDecoder { par: Some(par), shared, slot, flags: tx, stats, previous_ended_with_sync: true }
    }

    /// Queues a transfer (copied). Blocks only while twice as many transfers
    /// as workers (at least 4) wait to be applied. Empty transfers are ignored.
    pub fn submit(&mut self, transfer: &[u8]) {
        if transfer.is_empty() {
            return;
        }
        let ends_with_sync = ends_with_frame_sync(transfer);
        let only_sync = self.previous_ended_with_sync && only_frame_sync(transfer);
        self.previous_ended_with_sync = ends_with_sync;
        let _ = self.flags.send((ends_with_sync, only_sync, transfer.len()));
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
