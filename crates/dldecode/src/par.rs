//! Parallel decoding of whole USB transfers.
//!
//! Windows sends DisplayLink data in bulk transfers that end on command
//! boundaries, so transfers can be decoded independently. Workers turn each
//! transfer into an op list: Comp16 pixels decoded into a private arena,
//! Comp8 only walked (the 8-bit plane is not displayed), every other command
//! kept as raw bytes. One commit thread hands the op lists, in submission
//! order, to a [`Sink`] (the device model in `crates/displaylink`), which locks its
//! framebuffer for the whole
//! transfer, copies the pixels and processes the raw commands (registers,
//! fills, copies, table loads). The framebuffer therefore ends up exactly as
//! with sequential decoding. Transfers that cannot be decoded ahead (no
//! tables yet, tables changed meanwhile, a command split across transfers,
//! an unknown command, more pixels than the arena cap) go to the sink whole,
//! in order, with any bytes the previous transfer left unprocessed in front
//! of them.

use crate::headers::*;
use crate::{Tables, comp8_skip, comp16_into, wrap256};
use std::collections::{BTreeMap, VecDeque};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, RwLock};
use std::thread::JoinHandle;

/// Largest command fragment carried from one transfer to the next (here
/// and in displaylink's sequential decoder); more is dropped. A single
/// command is at most a few KB (a decompression table is 4096 * 9 bytes).
pub const MAX_CARRY: usize = 64 * 1024;

/// Pixel bytes a worker decodes ahead per transfer (a 1920x1080 frame is
/// just under it). A transfer that would need more (each Comp16 input bit
/// may emit a pixel, 16 times its size) is applied on the commit thread
/// instead, so workers never hold more than this per transfer.
const MAX_ARENA: usize = 4 << 20;

pub enum Op {
    Pixels { dst: usize, off: usize, len: usize },
    Raw { off: usize, len: usize },
}

struct Decoded {
    ops: Vec<Op>,
    arena: Vec<u8>,
    /// True if the whole transfer was decoded ahead.
    ok: bool,
    table_version: u64,
    /// Time the worker spent on it.
    decode_ns: u64,
}

#[inline(always)]
fn rd16(s: &[u8], p: usize) -> u16 {
    u16::from_le_bytes([s[p], s[p + 1]])
}

/// Length of a command other than Comp16/Comp8/LoadTable, starting after its
/// header, with the same completeness checks as the decoder. None if
/// incomplete or unknown.
fn cmd_len(header: u16, s: &[u8], p: usize) -> Option<usize> {
    let end = s.len();
    let rem = end - p;
    let w = wrap256;
    match header {
        SET_REGISTER => {
            if rem < 2 {
                return None;
            }
            let mut q = p + 2;
            let dword_end = end - (end - q) % 4;
            while q < dword_end {
                let d = u32::from_le_bytes([s[q], s[q + 1], s[q + 2], s[q + 3]]);
                if d & 0xffff != SET_REGISTER as u32 {
                    break;
                }
                q += 4;
            }
            Some(q - p)
        }
        WRITE8 => {
            if rem < 5 {
                return None;
            }
            let n = w(s[p + 3]);
            if rem - 4 < n { None } else { Some(4 + n) }
        }
        WRITE16 => {
            if rem < 5 {
                return None;
            }
            let n = w(s[p + 3]);
            if rem - 4 < n * 2 { None } else { Some(4 + n * 2) }
        }
        COPY8 | COPY16 => {
            if rem < 7 {
                None
            } else {
                Some(7)
            }
        }
        FILL8 | FILL16 => {
            let unit = if header == FILL8 { 2 } else { 3 };
            if rem < 4 + unit {
                return None;
            }
            let mut total = w(s[p + 3]) as i32;
            let mut q = p + 4;
            loop {
                if end - q < unit {
                    return None;
                }
                total -= w(s[q]) as i32;
                q += unit;
                if total <= 0 {
                    break;
                }
            }
            Some(q - p)
        }
        RLX8 => {
            if rem < 6 {
                return None;
            }
            let mut total = w(s[p + 3]) as i32;
            let mut q = p + 4;
            loop {
                if end - q < 2 {
                    return None;
                }
                let n = w(s[q]);
                q += 1;
                if end - q < n {
                    return None;
                }
                q += n;
                total -= n as i32;
                if total > 0 {
                    if q >= end {
                        return None;
                    }
                    total -= s[q] as i32;
                    q += 1;
                }
                if total <= 0 {
                    break;
                }
            }
            Some(q - p)
        }
        RLX16 => {
            if rem < 7 {
                return None;
            }
            let mut total = w(s[p + 3]) as i32;
            let mut q = p + 4;
            loop {
                let n = w(s[q]);
                q += 1;
                if q + n * 2 > end {
                    break;
                }
                q += n * 2;
                total -= n as i32;
                if total <= 0 || q >= end {
                    break;
                }
                let r = s[q] as i32;
                q += 1;
                if r > 0 {
                    total -= r;
                    if total <= 0 {
                        break;
                    }
                }
                if q >= end {
                    break;
                }
            }
            if total > 0 { None } else { Some(q - p) }
        }
        _ => None,
    }
}

/// Decodes one whole transfer into an op list (see the module docs).
fn decode_transfer(s: &[u8], t: Option<&Tables>, table_version: u64) -> Decoded {
    let mut out = Decoded { ops: Vec::new(), arena: Vec::new(), ok: false, table_version, decode_ns: 0 };
    let Some(t) = t else { return out };
    let end = s.len();
    let mut p = 0usize;
    while end - p >= 2 {
        let header = rd16(s, p);
        let cs = p + 2;
        match header {
            COMP16 => {
                let a = out.arena.len();
                if a + 512 + 16 > MAX_ARENA {
                    return out;
                }
                if out.arena.capacity() < a + 512 + 16 {
                    // Doubling, never past MAX_ARENA.
                    out.arena.reserve_exact(a.max(64 << 10).min(MAX_ARENA - a));
                }
                let (used, dst, len) = unsafe { comp16_into(t, &s[cs..], out.arena.as_mut_ptr().add(a)) };
                if used == 0 {
                    return out;
                }
                unsafe { out.arena.set_len(a + len) };
                match out.ops.last_mut() {
                    Some(Op::Pixels { dst: d, off, len: l }) if *d + *l == dst && *off + *l == a => *l += len,
                    _ => out.ops.push(Op::Pixels { dst, off: a, len }),
                }
                p = cs + used;
            }
            COMP8 => {
                let used = comp8_skip(t, &s[cs..]);
                if used == 0 {
                    return out;
                }
                p = cs + used;
            }
            FLUSH | TRAILING_DOUBLE_ZERO => p += 2,
            NOOP | TRAILING_ZERO => p += 1,
            LOAD_TABLE => return out,
            _ => match cmd_len(header, s, cs) {
                Some(n) => {
                    out.ops.push(Op::Raw { off: p, len: n + 2 });
                    p = cs + n;
                }
                None => return out,
            },
        }
    }
    // A single trailing byte means the last command continues in the next
    // transfer; let the sequential path handle it.
    out.ok = p == end;
    out
}

/// How a transfer was applied, passed to [`Sink::commit`].
#[derive(Clone, Copy, Debug)]
pub struct Applied {
    /// Decoded ahead by a worker; false if it went to the sink whole.
    pub ahead: bool,
    /// Bytes of the transfer (without the carried ones).
    pub bytes: usize,
    /// Worker time spent on it (also when the result was discarded).
    pub decode_ns: u64,
}

/// One transfer, handed to a [`Sink`] by the commit thread in submission order.
pub enum Commit<'a> {
    /// Decoded ahead by a worker: apply `ops` in order. Pixel ops copy
    /// `arena[off..off + len]` to framebuffer address `dst`; raw ops are
    /// commands `data[off..off + len]` to process whole (each is complete:
    /// the workers' length check mirrors the decoder's). The return value of
    /// [`Sink::commit`] is ignored.
    Ahead { data: &'a [u8], ops: &'a [Op], arena: &'a [u8] },
    /// Not decoded ahead (no tables yet, tables changed meanwhile, a carried
    /// fragment, an unknown command, too many pixels): process this stream (any fragment the
    /// previous transfer left, then the transfer) like the sequential
    /// decoder and return how many bytes were processed. The rest is put in
    /// front of the next transfer.
    Whole(&'a [u8]),
}

/// Receives the transfers on the commit thread. It owns everything the
/// commit touches (framebuffer, registers, dirty map), so a Rust owner can
/// keep its lock for the whole transfer instead of sharing a raw pointer.
pub trait Sink: Send + 'static {
    fn commit(&mut self, commit: Commit<'_>, applied: Applied) -> usize;
}

struct State {
    jobs: VecDeque<(u64, Arc<Vec<u8>>)>,
    results: BTreeMap<u64, (Arc<Vec<u8>>, Decoded)>,
    submitted: u64,
    committed: u64,
    /// Bytes of an unfinished command the last committed transfer left for the next one
    /// (kept here between commits, so [`Par::carry`] can read it).
    carry: Vec<u8>,
}

/// Current decompression tables with a version number, shared between the
/// workers and whoever loads tables (the sink).
#[derive(Default)]
pub struct TableSlot(RwLock<(u64, Option<Arc<Tables>>)>);

impl TableSlot {
    /// New tables (from a LoadDecompTable command). Transfers decoded with
    /// older tables are redone sequentially at commit.
    pub fn set_shared(&self, t: Arc<Tables>) {
        let mut g = self.0.write().unwrap();
        g.0 += 1;
        g.1 = Some(t);
    }
}

struct Shared {
    state: Mutex<State>,
    work: Condvar,
    done: Condvar,
    tables: Arc<TableSlot>,
    stop: AtomicBool,
    max_in_flight: u64,
}

pub struct Par {
    shared: Arc<Shared>,
    threads: Vec<JoinHandle<()>>,
}

impl Par {
    /// `workers` decoding threads and one commit thread that hands every
    /// transfer to `sink`. The sink must update `tables` for every
    /// LoadDecompTable it processes.
    pub fn with_sink(workers: usize, tables: Arc<TableSlot>, mut sink: Box<dyn Sink>) -> Par {
        let shared = Arc::new(Shared {
            state: Mutex::new(State { jobs: VecDeque::new(), results: BTreeMap::new(), submitted: 0, committed: 0, carry: Vec::new() }),
            work: Condvar::new(),
            done: Condvar::new(),
            tables,
            stop: AtomicBool::new(false),
            max_in_flight: (workers as u64 * 2).max(4),
        });
        let mut threads = Vec::new();
        for _ in 0..workers.max(1) {
            let sh = shared.clone();
            threads.push(std::thread::spawn(move || {
                loop {
                    let (seq, data) = {
                        let mut st = sh.state.lock().unwrap();
                        loop {
                            if let Some(job) = st.jobs.pop_front() {
                                break job;
                            }
                            if sh.stop.load(Ordering::Acquire) {
                                return;
                            }
                            st = sh.work.wait(st).unwrap();
                        }
                    };
                    let (version, t) = {
                        let g = sh.tables.0.read().unwrap();
                        (g.0, g.1.clone())
                    };
                    let start = std::time::Instant::now();
                    let mut decoded = decode_transfer(&data, t.as_deref(), version);
                    decoded.decode_ns = start.elapsed().as_nanos() as u64;
                    let mut st = sh.state.lock().unwrap();
                    st.results.insert(seq, (data, decoded));
                    sh.done.notify_all();
                }
            }));
        }
        let sh = shared.clone();
        threads.push(std::thread::spawn(move || {
            loop {
                let (data, decoded, mut carry) = {
                    let mut st = sh.state.lock().unwrap();
                    loop {
                        let next = st.committed;
                        if let Some((data, decoded)) = st.results.remove(&next) {
                            break (data, decoded, std::mem::take(&mut st.carry));
                        }
                        if sh.stop.load(Ordering::Acquire) && st.submitted == st.committed {
                            return;
                        }
                        st = sh.done.wait(st).unwrap();
                    }
                };
                let current = sh.tables.0.read().unwrap().0;
                let ahead = carry.is_empty() && decoded.ok && decoded.table_version == current;
                let applied = Applied { ahead, bytes: data.len(), decode_ns: decoded.decode_ns };
                if ahead {
                    sink.commit(Commit::Ahead { data: &data, ops: &decoded.ops, arena: &decoded.arena }, applied);
                } else {
                    let buf: Vec<u8>;
                    let s: &[u8] = if carry.is_empty() {
                        &data
                    } else {
                        let mut joined = std::mem::take(&mut carry);
                        joined.extend_from_slice(&data);
                        buf = joined;
                        &buf
                    };
                    // Keep a command fragment for the next transfer even if
                    // none of it could be decoded yet, like the sequential
                    // decoder; cap it so a stream that never parses cannot
                    // grow without bound.
                    let used = sink.commit(Commit::Whole(s), applied);
                    if used < s.len() && s.len() - used <= MAX_CARRY {
                        carry = s[used..].to_vec();
                    }
                }
                let mut st = sh.state.lock().unwrap();
                st.committed += 1;
                st.carry = carry;
                sh.done.notify_all();
            }
        }));
        Par { shared, threads }
    }

    /// Copies a transfer and queues it. Blocks only if too many transfers are
    /// already waiting (the decoder cannot keep up).
    pub fn submit(&self, data: &[u8]) {
        let data = Arc::new(data.to_vec());
        let mut st = self.shared.state.lock().unwrap();
        while st.submitted - st.committed >= self.shared.max_in_flight {
            st = self.shared.done.wait(st).unwrap();
        }
        let seq = st.submitted;
        st.submitted += 1;
        st.jobs.push_back((seq, data));
        self.shared.work.notify_one();
    }

    /// The unfinished command waiting for the next transfer, as of the last commit (call
    /// [`Par::flush`] first for everything submitted).
    pub fn carry(&self) -> Vec<u8> {
        self.shared.state.lock().unwrap().carry.clone()
    }

    /// Drops the unfinished command once everything submitted has been applied.
    pub fn discard_carry(&self) {
        self.flushed().carry.clear();
    }

    /// Waits until everything submitted has been applied.
    pub fn flush(&self) {
        drop(self.flushed());
    }

    fn flushed(&self) -> MutexGuard<'_, State> {
        let mut st = self.shared.state.lock().unwrap();
        while st.committed != st.submitted {
            st = self.shared.done.wait(st).unwrap();
        }
        st
    }
}

impl Drop for Par {
    fn drop(&mut self) {
        self.flush();
        // Set under the state lock: a thread that checked `stop` and is about to wait holds
        // it, so the flag and the notification below cannot fall between its check and
        // its wait.
        {
            let _state = self.shared.state.lock().unwrap();
            self.shared.stop.store(true, Ordering::Release);
        }
        self.shared.work.notify_all();
        self.shared.done.notify_all();
        for t in self.threads.drain(..) {
            let _ = t.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A table where every input bit emits a pixel turns 38 bytes into 512:
    /// the worker stops at the arena cap and leaves the transfer to the sink.
    #[test]
    fn arena_is_capped() {
        let t = Tables::build(&[(1, 0); 32]);
        let mut s = Vec::new();
        for i in 0..20_000u32 {
            let a = (i * 512) & 0xff_ffff;
            s.extend([0xaf, 0x78, (a >> 16) as u8, (a >> 8) as u8, a as u8, 0]);
            s.extend([0x5a; 32]);
        }
        let d = decode_transfer(&s, Some(&t), 0);
        assert!(!d.ok);
        assert!(d.arena.capacity() <= MAX_ARENA && d.arena.len() > MAX_ARENA - 1024, "{}", d.arena.capacity());
        let small = decode_transfer(&s[..38 * 100], Some(&t), 0);
        assert!(small.ok && small.arena.len() == 100 * 512);
    }
}
