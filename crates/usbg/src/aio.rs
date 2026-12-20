//! Bulk OUT reads with Linux native AIO. Linux only.
//!
//! [`BulkReader`] keeps `queued` reads submitted on the endpoint at all times.
//! It owns one buffer more than that: when a read completes, the spare buffer
//! is submitted at once, before the completed one is handed out, so the
//! endpoint is back to `queued` reads while the caller processes the data. A
//! failed read is resubmitted immediately as well. If a submit fails, the
//! buffers stay owned by the reader and every later call retries them first,
//! so a read is never lost. (An endpoint left without queued reads is what
//! froze the Windows DisplayLink driver.)
//!
//! FunctionFS behaviour (checked on the Pi, Linux 6.18): `io_submit` on an
//! endpoint the host has not enabled waits inside the kernel until it is
//! enabled (interruptible by a signal). With a non-blocking file it does not
//! wait: the read completes at once with `EAGAIN` (on an enabled endpoint it
//! stays queued either way). Errors of a read always arrive as its completion
//! (`ESHUTDOWN` when the host disables the endpoint, `EINTR`, `EAGAIN`), and
//! [`BulkReader::next`] resubmits it. UsbKVM's receive loop uses a non-blocking
//! file and queues reads only while the host has the function enabled, so it
//! never waits in the kernel for the host.

use std::collections::VecDeque;
use std::fs::File;
use std::io;
use std::os::fd::AsRawFd;
use std::time::Duration;

/// DisplayLink receive setup: 8 queued reads.
pub const DL_QUEUED_READS: usize = 8;
/// 2 MiB per read.
pub const DL_TRANSFER_SIZE: usize = 2 * 1024 * 1024;

const IOCB_CMD_PREAD: u16 = 0;

/// `struct iocb` of `linux/aio_abi.h` (little-endian layout).
#[repr(C)]
#[derive(Clone, Copy, Default)]
struct Iocb {
    aio_data: u64,
    aio_key: u32,
    aio_rw_flags: i32,
    aio_lio_opcode: u16,
    aio_reqprio: i16,
    aio_fildes: u32,
    aio_buf: u64,
    aio_nbytes: u64,
    aio_offset: i64,
    aio_reserved2: u64,
    aio_flags: u32,
    aio_resfd: u32,
}

/// `struct io_event`.
#[repr(C)]
#[derive(Clone, Copy, Default)]
struct IoEvent {
    data: u64,
    obj: u64,
    res: i64,
    res2: i64,
}

const _: () = assert!(std::mem::size_of::<Iocb>() == 64);
const _: () = assert!(std::mem::size_of::<IoEvent>() == 32);

fn sys_ret(r: libc::c_long) -> io::Result<libc::c_long> {
    if r < 0 { Err(io::Error::last_os_error()) } else { Ok(r) }
}

/// Counters for statistics.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct BulkStats {
    pub transfers: u64,
    pub bytes: u64,
    pub read_errors: u64,
    pub submit_errors: u64,
}

/// N reads kept queued on a bulk OUT endpoint.
pub struct BulkReader {
    ctx: libc::c_ulong,
    file: File,
    transfer_size: usize,
    queued_target: usize,
    /// `transfer_size` bytes each; never moved or resized.
    bufs: Vec<Box<[u8]>>,
    /// One per buffer, at a stable address while the read is in flight.
    iocbs: Box<[Iocb]>,
    in_flight: Vec<bool>,
    /// Buffers owned by the reader, waiting to be submitted.
    free: VecDeque<usize>,
    /// The buffer handed out by the last `next`, freed on the next call.
    current: Option<usize>,
    stats: BulkStats,
}

impl AsRawFd for BulkReader {
    fn as_raw_fd(&self) -> std::os::fd::RawFd {
        self.file.as_raw_fd()
    }
}

impl BulkReader {
    /// Sets up an AIO context and `queued + 1` buffers of
    /// `transfer_size` bytes for `file` (an OUT endpoint opened
    /// blocking with [`crate::ffs::open_ep`]). Nothing is submitted yet; call
    /// [`BulkReader::submit`] (on FunctionFS it waits until the host enables
    /// the endpoint) or just [`BulkReader::next`].
    pub fn new(file: File, queued: usize, transfer_size: usize) -> io::Result<Self> {
        if queued == 0 || transfer_size == 0 {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "queued and transfer_size must be positive"));
        }
        let mut ctx: libc::c_ulong = 0;
        // SAFETY: io_setup writes the context id to ctx.
        sys_ret(unsafe { libc::syscall(libc::SYS_io_setup, queued as libc::c_long, &mut ctx as *mut libc::c_ulong) })?;
        let count = queued + 1;
        let bufs = (0..count).map(|_| vec![0u8; transfer_size].into_boxed_slice()).collect();
        Ok(Self {
            ctx,
            file,
            transfer_size,
            queued_target: queued,
            bufs,
            iocbs: vec![Iocb::default(); count].into_boxed_slice(),
            in_flight: vec![false; count],
            free: (0..count).collect(),
            current: None,
            stats: BulkStats::default(),
        })
    }

    /// The DisplayLink setup: 8 reads of 2 MiB.
    pub fn displaylink(file: File) -> io::Result<Self> {
        Self::new(file, DL_QUEUED_READS, DL_TRANSFER_SIZE)
    }

    /// Reads submitted and not yet reaped (a read that already failed counts
    /// until [`BulkReader::next`] reaps and resubmits it).
    pub fn queued(&self) -> usize {
        self.in_flight.iter().filter(|&&f| f).count()
    }

    pub fn queued_target(&self) -> usize {
        self.queued_target
    }

    /// Changes how many reads are kept queued (at most the `queued` of
    /// [`BulkReader::new`]). With fewer, completions are handed out without a new read
    /// until the queue is down to it: at 0 the endpoint ends up with no read queued, so the
    /// controller NAKs what the host sends and nothing more arrives (or is lost) until
    /// reads are queued again.
    pub fn set_queued_target(&mut self, queued: usize) {
        self.queued_target = queued.min(self.bufs.len() - 1);
    }

    pub fn stats(&self) -> BulkStats {
        self.stats
    }

    fn prep(&mut self, i: usize) {
        let buf = self.bufs[i].as_mut_ptr();
        self.iocbs[i] = Iocb {
            aio_data: i as u64,
            aio_lio_opcode: IOCB_CMD_PREAD,
            aio_fildes: self.file.as_raw_fd() as u32,
            aio_buf: buf as u64,
            aio_nbytes: self.transfer_size as u64,
            ..Iocb::default()
        };
    }

    /// Submits free buffers until `queued` reads are in flight. On an error
    /// the unsubmitted buffers stay free and are retried by the next call.
    pub fn submit(&mut self) -> io::Result<()> {
        while self.queued() < self.queued_target {
            let want = self.queued_target - self.queued();
            let batch: Vec<usize> = self.free.iter().copied().take(want).collect();
            if batch.is_empty() {
                return Ok(());
            }
            for &i in &batch {
                self.prep(i);
            }
            let mut ptrs: Vec<*mut Iocb> = batch.iter().map(|&i| &mut self.iocbs[i] as *mut Iocb).collect();
            // SAFETY: the iocbs and their buffers stay alive and unmoved until
            // their completion is reaped or the context is destroyed in Drop.
            let r = unsafe { libc::syscall(libc::SYS_io_submit, self.ctx, ptrs.len() as libc::c_long, ptrs.as_mut_ptr()) };
            let n = match sys_ret(r) {
                Ok(n) => n as usize,
                Err(e) => {
                    self.stats.submit_errors += 1;
                    return Err(e);
                }
            };
            if n == 0 {
                self.stats.submit_errors += 1;
                return Err(io::Error::other("io_submit accepted no reads"));
            }
            for &i in &batch[..n] {
                self.in_flight[i] = true;
            }
            // On a partial submit the next round retries the rest and
            // reports the kernel's error for the first refused read.
            self.free.retain(|i| !batch[..n].contains(i));
        }
        Ok(())
    }

    fn reap(&mut self, timeout: Option<Duration>) -> io::Result<Option<IoEvent>> {
        let mut ev = IoEvent::default();
        let ts = timeout.map(|t| libc::timespec { tv_sec: t.as_secs() as libc::time_t, tv_nsec: t.subsec_nanos() as libc::c_long });
        let tsp = ts.as_ref().map_or(std::ptr::null(), |t| t as *const libc::timespec);
        // SAFETY: one event slot, optional timeout.
        let r = unsafe { libc::syscall(libc::SYS_io_getevents, self.ctx, 1 as libc::c_long, 1 as libc::c_long, &mut ev, tsp) };
        Ok((sys_ret(r)? == 1).then_some(ev))
    }

    /// Waits for the next completed read (up to `timeout`; `None` waits
    /// forever) and hands it out with the endpoint already refilled to
    /// `queued` reads. `Ok(None)` on timeout. A failed read is resubmitted
    /// and returned as `Err` (for example `ESHUTDOWN` when the host disabled
    /// the endpoint); call again. `EINTR` is returned as `Interrupted`.
    pub fn next(&mut self, timeout: Option<Duration>) -> io::Result<Option<Transfer<'_>>> {
        if let Some(i) = self.current.take() {
            self.free.push_back(i);
        }
        let submitted = self.submit();
        if self.queued() == 0 {
            submitted?;
            return Err(io::Error::other("no reads queued"));
        }
        let Some(ev) = self.reap(timeout)? else {
            return Ok(None);
        };
        let i = ev.data as usize;
        self.in_flight[i] = false;
        if ev.res < 0 {
            self.stats.read_errors += 1;
            self.free.push_front(i);
            let _ = self.submit();
            return Err(io::Error::from_raw_os_error(-ev.res as i32));
        }
        // Refill before handing out: the spare buffer replaces this one.
        let _ = self.submit();
        let len = (ev.res as usize).min(self.transfer_size);
        self.stats.transfers += 1;
        self.stats.bytes += len as u64;
        self.current = Some(i);
        Ok(Some(Transfer { buf: &self.bufs[i], len }))
    }
}

impl Drop for BulkReader {
    fn drop(&mut self) {
        // Cancels the reads in flight and waits for them, so the buffers are
        // no longer referenced by the kernel when they are freed.
        // SAFETY: ctx came from io_setup.
        unsafe { libc::syscall(libc::SYS_io_destroy, self.ctx) };
    }
}

/// One completed read: the first `len` bytes of its buffer.
pub struct Transfer<'a> {
    buf: &'a [u8],
    len: usize,
}

impl Transfer<'_> {
    pub fn len(&self) -> usize {
        self.len
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    pub fn data(&self) -> &[u8] {
        &self.buf[..self.len]
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    /// Native AIO on a regular file completes at submit time, which is enough
    /// to check the queue bookkeeping and the spare buffer.
    #[test]
    fn keeps_reads_queued() {
        let path = std::env::temp_dir().join(format!("usbg-aio-{}", std::process::id()));
        let content: Vec<u8> = (0..3000u32).map(|i| (i % 251) as u8).collect();
        std::fs::File::create(&path).unwrap().write_all(&content).unwrap();
        let file = File::open(&path).unwrap();
        let mut rd = BulkReader::new(file, 3, 4096).unwrap();
        assert_eq!(rd.queued(), 0);
        rd.submit().unwrap();
        assert_eq!(rd.queued(), 3);
        let mut seen = std::collections::HashSet::new();
        for _ in 0..10 {
            let t = rd.next(Some(Duration::from_secs(5))).unwrap().expect("a completed read");
            assert_eq!(t.data(), &content[..]);
            seen.insert(t.buf.as_ptr() as usize);
            // Refilled before the data was handed out.
            assert_eq!(rd.queued(), 3);
        }
        // All four buffers (three queued plus the spare) take turns.
        assert_eq!(seen.len(), 4);
        assert_eq!(rd.stats().transfers, 10);
        assert_eq!(rd.stats().bytes, 30000);
        drop(rd);
        std::fs::remove_file(&path).unwrap();
    }

    /// Draining: with a target of 0 the completions come out and nothing is queued again,
    /// then the old target fills the queue again.
    #[test]
    fn the_queue_drains_to_a_lower_target() {
        let path = std::env::temp_dir().join(format!("usbg-aio-drain-{}", std::process::id()));
        std::fs::File::create(&path).unwrap().write_all(&[7u8; 100]).unwrap();
        let mut rd = BulkReader::new(File::open(&path).unwrap(), 3, 4096).unwrap();
        rd.submit().unwrap();
        rd.set_queued_target(0);
        let mut drained = 0;
        while rd.queued() > 0 {
            assert_eq!(rd.next(Some(Duration::from_secs(5))).unwrap().expect("a completed read").len(), 100);
            drained += 1;
        }
        assert_eq!(drained, 3);
        assert!(rd.next(Some(Duration::ZERO)).is_err(), "no read queued");
        rd.set_queued_target(99);
        assert_eq!(rd.queued_target(), 3);
        rd.submit().unwrap();
        assert_eq!(rd.queued(), 3);
        drop(rd);
        std::fs::remove_file(&path).unwrap();
    }

    #[test]
    fn failed_reads_are_resubmitted() {
        // A write-only file makes every read fail with EBADF at completion or
        // submit time; either way no buffer may be lost.
        let path = std::env::temp_dir().join(format!("usbg-aio-wo-{}", std::process::id()));
        let file = std::fs::OpenOptions::new().write(true).create(true).truncate(true).open(&path).unwrap();
        let mut rd = BulkReader::new(file, 2, 64).unwrap();
        for _ in 0..3 {
            assert!(rd.next(Some(Duration::from_millis(10))).is_err());
            assert_eq!(rd.queued() + rd.free.len(), 3);
        }
        drop(rd);
        std::fs::remove_file(&path).unwrap();
    }
}
