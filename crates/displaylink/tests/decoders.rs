//! Sequential and parallel decoding give the same device state as one
//! `Device::process` over the whole stream, with frame syncs observed at the
//! same points; and the recorded Windows stream gives the reference hash.

use displaylink::{Device, Edid, FB_LEN, NoObserver, Observer, ParallelDecoder, ParallelStats, SequentialDecoder, SharedDevice, TransferInfo, replay};
use std::io::Write;
use std::sync::{Arc, Mutex};

mod common;
use common::*;

const WINDOW: usize = 1 << 20;

/// A random valid command stream: every command kind, table loads (a second
/// one mid-stream), register runs with frame syncs, padding. Commands stay
/// under 1000 bytes so any split can be carried. `addr` picks the addresses.
fn random_stream(rng: &mut Rng, commands: usize, addr: fn(&mut Rng) -> usize) -> (Vec<u8>, u64, Vec<usize>) {
    let mut s = Vec::new();
    let mut ends = Vec::new();
    let mut syncs = 0;
    let mut table: Vec<(u16, u16)> = Vec::new();
    let a24 = |a: usize| [(a >> 16) as u8, (a >> 8) as u8, a as u8];
    for i in 0..commands {
        ends.push(s.len());
        if i == 0 || i == commands / 2 {
            let length = 16 + rng.below(44) as usize;
            table = random_table(rng, length);
            s.extend(table_command(&table));
            continue;
        }
        match rng.below(14) {
            0 => {
                // A register run; sometimes a sync, sometimes a lock.
                for _ in 0..1 + rng.below(6) {
                    let (a, v) = match rng.below(6) {
                        0 => (0xff, 1 + rng.below(3) as u8),
                        1 => (0xff, 0),
                        _ => ([0x0f, 0x10, 0x17, 0x18, 0x20, 0x21, 0x22, 0x23, 0x24, 0x25, 0x1f][rng.below(11) as usize], rng.byte()),
                    };
                    if a == 0xff && v != 0 {
                        syncs += 1;
                    }
                    s.extend([0xaf, 0x20, a, v]);
                }
            }
            1 | 2 => {
                let n = 1 + rng.below(256) as usize;
                s.extend([0xaf, if rng.below(2) == 0 { 0x60 } else { 0x68 }]);
                let wide = s[s.len() - 1] == 0x68;
                s.extend(a24(addr(rng)));
                s.push(n as u8);
                s.extend((0..n * if wide { 2 } else { 1 }).map(|_| rng.byte()));
            }
            3 => {
                let wide = rng.below(2) == 0;
                let total = 1 + rng.below(256) as i32;
                s.extend([0xaf, if wide { 0x69 } else { 0x61 }]);
                s.extend(a24(addr(rng)));
                s.push(total as u8);
                let mut left = total;
                while left > 0 {
                    let n = 1 + rng.below(256) as i32;
                    s.push(n as u8);
                    s.push(rng.byte());
                    if wide {
                        s.push(rng.byte());
                    }
                    left -= n;
                }
            }
            4 => {
                s.extend([0xaf, if rng.below(2) == 0 { 0x62 } else { 0x6a }]);
                s.extend(a24(addr(rng)));
                s.push(rng.byte());
                s.extend(a24(addr(rng)));
            }
            5 | 6 => {
                let wide = rng.below(2) == 0;
                let total = 1 + rng.below(256) as i32;
                s.extend([0xaf, if wide { 0x6b } else { 0x63 }]);
                s.extend(a24(addr(rng)));
                s.push(total as u8);
                let mut left = total;
                loop {
                    let n = 1 + rng.below(left.min(40) as u64) as i32;
                    s.push(n as u8);
                    s.extend((0..n * if wide { 2 } else { 1 }).map(|_| rng.byte()));
                    left -= n;
                    if left <= 0 {
                        break;
                    }
                    let r = rng.below(left as u64 + 1) as i32;
                    s.push(r as u8);
                    left -= r;
                    if left <= 0 {
                        break;
                    }
                }
            }
            7..=11 => {
                let wide = rng.below(5) != 0;
                let mut cmd = a24(addr(rng) & !1).to_vec();
                cmd.push(rng.byte());
                cmd.extend((0..900).map(|_| rng.byte()));
                if let Some((used, _)) = reference_comp(&table, if wide { 8 } else { 0 }, &cmd) {
                    s.extend([0xaf, if wide { 0x78 } else { 0x70 }]);
                    s.extend(&cmd[..used]);
                }
            }
            12 => s.extend([0xaf, 0xa0]),
            _ => s.extend([[0xaf, 0xaf, 0xa0].as_slice(), &[0, 0], &[0, 0xaf, 0xa0]][rng.below(3) as usize]),
        }
    }
    (s, syncs, ends)
}

/// Splits into transfers of at least 1100 bytes (so a carried fragment
/// always completes in the next one), mostly on command boundaries like
/// Windows does, sometimes anywhere.
fn split<'a>(rng: &mut Rng, s: &'a [u8], ends: &[usize]) -> Vec<&'a [u8]> {
    let mut out = Vec::new();
    let mut p = 0;
    while p < s.len() {
        let mut q = (p + 1100 + rng.below(6000) as usize).min(s.len());
        if rng.below(4) != 0 {
            q = ends.iter().copied().find(|&e| e >= q).unwrap_or(s.len());
        }
        out.push(&s[p..q]);
        p = q;
    }
    out
}

/// FNV-1a over 8-byte words (whole ones only).
fn fnv(b: &[u8]) -> u64 {
    b.as_chunks::<8>().0.iter().fold(0xcbf2_9ce4_8422_2325u64, |h, &x| (h ^ u64::from_le_bytes(x)).wrapping_mul(0x100_0000_01b3))
}

/// Records a hash of the framebuffer window and the mode at every sync, and
/// the transfers it is told about.
#[derive(Default)]
struct Recorder {
    syncs: Mutex<Vec<(u64, u32)>>,
    transfers: Mutex<Vec<TransferInfo>>,
}

impl Observer for Recorder {
    fn frame_sync(&self, device: &mut Device) {
        self.syncs.lock().unwrap().push((fnv(&device.framebuffer()[..WINDOW + 1024]), device.mode().width));
    }

    fn transfer_processed(&self, info: TransferInfo) {
        self.transfers.lock().unwrap().push(info);
    }
}

/// The decoder with `workers` threads, sequential with 0.
enum Decoder {
    Sequential(SequentialDecoder),
    Parallel(ParallelDecoder),
}

impl Decoder {
    fn new(shared: &Arc<SharedDevice>, workers: usize, observer: Arc<dyn Observer>) -> Decoder {
        match workers {
            0 => Decoder::Sequential(SequentialDecoder::new(shared.clone(), observer)),
            _ => Decoder::Parallel(ParallelDecoder::new(shared.clone(), workers, observer)),
        }
    }

    fn submit(&mut self, transfer: &[u8]) {
        match self {
            Decoder::Sequential(d) => d.submit(transfer),
            Decoder::Parallel(d) => d.submit(transfer),
        }
    }

    /// Submits `transfers`, waiting once: after the first table, so that what follows is
    /// decoded ahead however slow the workers start (later tables race with them).
    fn submit_all(&mut self, transfers: &[&[u8]]) {
        let first_table = transfers.iter().position(|t| t.windows(4).any(|w| w == [0xaf, 0xe0, 0x26, 0x38]));
        for (i, t) in transfers.iter().enumerate() {
            self.submit(t);
            if first_table == Some(i) {
                self.flush();
            }
        }
    }

    fn discard_carry(&mut self) {
        match self {
            Decoder::Sequential(d) => d.discard_carry(),
            Decoder::Parallel(d) => d.discard_carry(),
        }
    }

    fn flush(&self) {
        if let Decoder::Parallel(d) = self {
            d.flush();
        }
    }

    /// The unfinished command left once everything submitted has been applied.
    fn carry(&self) -> Vec<u8> {
        self.flush();
        match self {
            Decoder::Sequential(d) => d.carry(),
            Decoder::Parallel(d) => d.carry(),
        }
    }
}

struct Outcome {
    device: Device,
    syncs: Vec<(u64, u32)>,
    transfers: Vec<TransferInfo>,
    carry: Vec<u8>,
}

/// What a decoder reports of each transfer besides how it was decoded.
fn flags(transfers: &[TransferInfo]) -> Vec<(bool, bool, usize)> {
    transfers.iter().map(|t| (t.ends_with_sync, t.only_sync, t.bytes)).collect()
}

/// The registers of a mode, written under the register lock, then a sync alone.
fn mode_set(width: u16, height: u16) -> Vec<u8> {
    let ([w1, w0], [h1, h0]) = (width.to_be_bytes(), height.to_be_bytes());
    [(0xff, 0), (0x0f, w1), (0x10, w0), (0x17, h1), (0x18, h0), (0xff, 1)].iter().flat_map(|&(a, v)| [0xaf, 0x20, a, v]).collect()
}

/// Decodes `transfers`, which must leave no unfinished command.
fn run(transfers: &[&[u8]], workers: usize) -> Outcome {
    let o = run_all(transfers, workers);
    assert_eq!(o.carry, []);
    o
}

fn run_all(transfers: &[&[u8]], workers: usize) -> Outcome {
    let shared = SharedDevice::new(device());
    let rec = Arc::new(Recorder::default());
    let mut dec = Decoder::new(&shared, workers, rec.clone());
    dec.submit_all(transfers);
    let carry = dec.carry();
    if let Decoder::Parallel(par) = &dec {
        let st = par.stats();
        assert_eq!(st.ahead + st.sequential, transfers.len() as u64);
    }
    drop(dec);
    let rec = Arc::into_inner(rec).unwrap();
    Outcome { device: shared.into_inner().unwrap(), syncs: rec.syncs.into_inner().unwrap(), transfers: rec.transfers.into_inner().unwrap(), carry }
}

#[test]
fn sequential_and_parallel_match_one_process() {
    let mut rng = Rng(0x2545_f491_4f6c_dd1d);
    for round in 0..6 {
        let (stream, syncs, ends) = random_stream(&mut rng, 3000, |rng| rng.below(WINDOW as u64) as usize);
        let mut whole = device();
        assert_eq!(whole.process(&stream), stream.len());
        let events = whole.take_events();
        assert_eq!((events.errors, events.frame_syncs), (0, syncs), "round {round}: {:?}", events.last_error);
        let transfers = split(&mut rng, &stream, &ends);
        let seq = run(&transfers, 0);
        assert_eq!(seq.syncs.len() as u64, syncs);
        assert_eq!(seq.transfers.len(), transfers.len());
        for workers in [1, 3] {
            let par = run(&transfers, workers);
            for (name, o) in [("sequential", &seq), ("parallel", &par)] {
                assert!(o.device.framebuffer() == whole.framebuffer(), "round {round} {name} {workers}: framebuffer");
                assert_eq!(o.device.mode(), whole.mode(), "round {round} {name}");
                assert_eq!(o.device.registers(), whole.registers(), "round {round} {name}");
                assert_eq!(o.device.dirty().bits(), whole.dirty().bits(), "round {round} {name}: dirty map");
            }
            assert_eq!(par.syncs, seq.syncs, "round {round} {workers}: frames at the syncs");
            assert_eq!(flags(&par.transfers), flags(&seq.transfers), "round {round} {workers}");
            assert!(par.transfers.iter().map(|t| t.bytes).eq(transfers.iter().map(|t| t.len())));
            let ahead = par.transfers.iter().filter(|t| t.ahead).count();
            assert!(ahead > transfers.len() / 4, "round {round}: only {ahead} of {} decoded ahead", transfers.len());
        }
    }
}

/// A panic in one of a decoder's threads (which have no name) ends the process, as in the
/// release build: the test would wait for that thread for ever.
fn abort_on_decoder_panic() {
    let hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        if std::thread::current().name().is_some() {
            return hook(info);
        }
        // Not eprintln!, which the test harness captures.
        let _ = writeln!(std::io::stderr(), "decoder thread: {info}");
        std::process::abort();
    }));
}

/// Damages about one command in 40 of the valid stream `s` (a byte changed, its end cut or
/// repeated) and splits the result into transfers, five of six on command boundaries.
fn damage(rng: &mut Rng, s: &[u8], ends: &[usize]) -> Vec<Vec<u8>> {
    let mut out = vec![Vec::new()];
    let mut room = 0;
    for (i, &start) in ends.iter().enumerate() {
        let mut command = s[start..ends.get(i + 1).copied().unwrap_or(s.len())].to_vec();
        if command.len() > 1 && rng.below(40) == 0 {
            let at = 1 + rng.below(command.len() as u64 - 1) as usize;
            match rng.below(3) {
                0 => command[at] = rng.byte(),
                1 => command.truncate(at),
                _ => command.extend_from_within(at..),
            }
        }
        let last = out.last_mut().unwrap();
        last.extend(&command);
        if last.len() > room {
            let cut = if rng.below(6) == 0 { rng.below(command.len() as u64 + 1) as usize } else { 0 };
            let rest = last.split_off(last.len() - cut);
            out.push(rest);
            room = rng.below(600) as usize;
        }
    }
    out.retain(|t| !t.is_empty());
    out
}

/// Damaged streams, with addresses up to the last one: both decoders do the same with them,
/// whatever that is. The parallel one has its own copy of every command's length rules.
#[test]
fn damaged_streams_decode_alike() {
    abort_on_decoder_panic();
    let mut rng = Rng(0x9e37_79b9_7f4a_7c15);
    let addr = |rng: &mut Rng| if rng.below(4) == 0 { 0xff_ffff - rng.below(600) as usize } else { rng.below(1 << 14) as usize };
    let (mut total, mut ahead, mut errors) = (0, 0, 0);
    for round in 0..6 {
        let mut decoders = [0, 1, 3].map(|workers| {
            let (shared, rec) = (SharedDevice::new(device()), Arc::new(Recorder::default()));
            (Decoder::new(&shared, workers, rec.clone()), shared, rec)
        });
        for stream in 0..50 {
            let (valid, _, ends) = random_stream(&mut rng, 100, addr);
            // The first stream of a device has no table until its middle.
            let transfers = damage(&mut rng, &valid, &ends[(stream == 0) as usize..]);
            let transfers: Vec<&[u8]> = transfers.iter().map(|t| &t[..]).collect();
            for (decoder, shared, _) in &mut decoders {
                shared.lock().dirty_mut().clear();
                decoder.submit_all(&transfers);
                decoder.flush();
            }
            let [(sequential, expected, seq), parallel @ ..] = &decoders;
            let expected = expected.lock();
            let seq_transfers = std::mem::take(&mut *seq.transfers.lock().unwrap());
            let seq_syncs = std::mem::take(&mut *seq.syncs.lock().unwrap());
            for (decoder, shared, par) in parallel {
                let device = shared.lock();
                let at = format!("round {round}, stream {stream}");
                assert!(device.framebuffer() == expected.framebuffer(), "{at}: framebuffer");
                assert_eq!(device.registers(), expected.registers(), "{at}");
                assert_eq!(device.mode(), expected.mode(), "{at}");
                assert_eq!(device.dirty().bits(), expected.dirty().bits(), "{at}: dirty map");
                assert_eq!(device.events_snapshot(), expected.events_snapshot(), "{at}");
                assert_eq!(std::mem::take(&mut *par.syncs.lock().unwrap()), seq_syncs, "{at}: frames at the syncs");
                let par_transfers = std::mem::take(&mut *par.transfers.lock().unwrap());
                assert_eq!(flags(&par_transfers), flags(&seq_transfers), "{at}");
                assert_eq!(decoder.carry(), sequential.carry(), "{at}");
                total += transfers.len();
                ahead += par_transfers.iter().filter(|t| t.ahead).count();
            }
        }
        errors += decoders[0].1.lock().decode_errors();
    }
    assert!(ahead > total / 4 && errors > 100, "{ahead} of {total} transfers decoded ahead, {errors} errors");
}

/// A pixel write split so that its last bytes (a black pixel, zeros) arrive with a
/// frame sync: that transfer changes a pixel, so neither decoder calls it sync-only.
#[test]
fn a_carried_black_pixel_is_not_sync_only() {
    let first: &[u8] = &[0xaf, 0x68, 0, 0, 0, 1, 0];
    let second: &[u8] = &[0, 0xaf, 0x20, 0xff, 1];
    for workers in [0, 1, 3] {
        let o = run(&[first, second], workers);
        let only_sync: Vec<bool> = o.transfers.iter().map(|t| t.only_sync).collect();
        assert_eq!(only_sync, [false, false], "{workers} workers");
    }
    // Sync-only transfers stay sync-only (idle Windows sends many), also when a byte of
    // padding is left for the next one.
    for sync in [&[0xaf, 0x20, 0xff, 1][..], &[0xaf, 0x20, 0xff, 1, 0], &[0xaf, 0x20, 0xff, 1, 0xaf, 0xaf]] {
        for workers in [0, 3] {
            let o = run_all(&[sync; 3], workers);
            assert!(o.transfers.iter().all(|t| t.only_sync && t.ends_with_sync), "{workers} workers: {sync:x?}");
        }
    }
}

/// A pixel write split after data that looks like a frame sync: the first transfer does not
/// end a frame, and the second, which ends the write with zeros, is not sync-only.
#[test]
fn a_split_write_that_looks_like_a_sync_is_not_one() {
    let first: &[u8] = &[0xaf, 0x60, 0, 0, 0x40, 6, 0xaf, 0x20, 0xff, 1];
    let second: &[u8] = &[0, 0, 0xaf, 0x20, 0xff, 1];
    for workers in [0, 1, 3] {
        let o = run(&[first, second], workers);
        assert_eq!(flags(&o.transfers), [(false, false, 10), (true, false, 6)], "{workers} workers");
    }
}

/// Registers written while locked and applied by a sync alone in the next transfer change
/// the screen: that transfer is not sync-only.
#[test]
fn a_sync_that_applies_a_mode_is_not_sync_only() {
    let mode = mode_set(640, 480);
    let (registers, sync) = mode.split_at(mode.len() - 4);
    for workers in [0, 1, 3] {
        let o = run(&[registers, sync, sync], workers);
        assert_eq!((o.device.mode().width, o.device.mode().height), (640, 480));
        assert_eq!(flags(&o.transfers), [(false, false, 20), (true, false, 4), (true, true, 4)], "{workers} workers");
    }
}

/// Both decoders carry what a transfer left, also a transfer whose first
/// command is incomplete, up to 64 KiB, and drop more.
#[test]
fn carry_rules() {
    let never = table_command(&[(1, 1); 32]);
    let mut endless = vec![0xaf, 0x78, 0, 0x40, 0, 1];
    endless.resize(40_000, 0x55);
    let more = vec![0x55; 40_000];
    let transfers: Vec<&[u8]> = vec![
        &[0xaf, 0xa0, 0xaf, 0x60, 0, 0, 0x10, 2, 5], // a Write8 split after a flush
        &[6, 0xaf, 0xa0],
        &[0xaf, 0x60, 0, 0, 0x20, 2, 7], // nothing processed
        &[8, 0xaf, 0xa0],
        &never,   // no jump back to the root: a Comp16 never ends
        &endless, // carried
        &more,    // 80 000 bytes left: dropped
        &[0xaf, 0x60, 0, 0, 0x30, 1, 9],
    ];
    let shared = SharedDevice::new(device());
    let mut dec = SequentialDecoder::new(shared.clone(), Arc::new(NoObserver));
    for (t, carried) in transfers.iter().zip([7, 0, 7, 0, 0, 40_000, 0, 0]) {
        dec.submit(t);
        assert_eq!(dec.carried(), carried);
    }
    assert_eq!(dec.overflows, 1);
    drop(dec);
    let d = shared.into_inner().unwrap();
    let fb = d.framebuffer();
    assert_eq!((&fb[0x10..0x12], &fb[0x20..0x22], fb[0x30]), (&[5u8, 6][..], &[7u8, 8][..], 9));
    assert_eq!(d.events_snapshot().errors, 0);
    assert!(run(&transfers, 2).device.framebuffer() == fb);

    // The parallel decoder reports the same carry once flushed.
    let shared = SharedDevice::new(device());
    let mut dec = ParallelDecoder::new(shared.clone(), 2, Arc::new(NoObserver));
    for (t, carried) in transfers.iter().zip([7, 0, 7, 0, 0, 40_000, 0, 0]) {
        dec.submit(t);
        dec.flush();
        assert_eq!(dec.carried(), carried);
    }
}

/// A pixel write split after data bytes that look like a frame sync (`af 20 ff 01`): the
/// transfer seems to end on a sync, but its command goes on, and both decoders say so.
#[test]
fn a_split_write_that_looks_like_a_sync_is_carried() {
    let first: &[u8] = &[0xaf, 0x60, 0, 0, 0x40, 6, 0xaf, 0x20, 0xff, 1];
    assert!(displaylink::ends_with_frame_sync(first));
    let rest: &[u8] = &[2, 3];
    let shared = SharedDevice::new(device());
    let mut sequential = SequentialDecoder::new(shared, Arc::new(NoObserver));
    sequential.submit(first);
    assert_eq!(sequential.carried(), first.len());
    let mut parallel = ParallelDecoder::new(SharedDevice::new(device()), 2, Arc::new(NoObserver));
    parallel.submit(first);
    parallel.flush();
    assert_eq!(parallel.carry(), first);
    assert_eq!(sequential.carry(), first);

    // Handed to a new decoder as a transfer of its own (a restart in place), the command
    // ends with the next transfer as if nothing happened.
    let restarted = SharedDevice::new(device());
    let mut next = ParallelDecoder::new(restarted.clone(), 2, Arc::new(NoObserver));
    next.submit(&parallel.carry());
    next.submit(rest);
    next.flush();
    assert_eq!(next.carried(), 0);
    drop(next);
    assert_eq!(&restarted.into_inner().unwrap().framebuffer()[0x40..0x46], &[0xaf, 0x20, 0xff, 1, 2, 3]);
    parallel.submit(rest);
    parallel.flush();
    assert_eq!(parallel.carried(), 0);
}

/// The host goes away in the middle of a command: without the fragment, what it sends when
/// it is back decodes from its first command on (the mode set comes first).
#[test]
fn a_discarded_fragment_does_not_swallow_the_next_mode_set() {
    let mut cut = vec![0xaf, 0x68, 0, 0, 0, 0]; // 256 pixels
    cut.extend([7; 100]);
    for workers in [0, 2] {
        let shared = SharedDevice::new(device());
        let mut dec = Decoder::new(&shared, workers, Arc::new(NoObserver));
        dec.submit(&cut);
        dec.discard_carry();
        dec.submit(&mode_set(640, 480));
        assert_eq!(dec.carry(), [], "{workers} workers");
        let device = shared.lock();
        assert_eq!((device.mode().width, device.mode().height, device.decode_errors()), (640, 480, 0), "{workers} workers");
    }
}

/// A decompression table split across two transfers, the first holding only
/// its start, loads with both decoders.
#[test]
fn table_split_across_transfers_loads() {
    let mut rng = Rng(0x1234_5678_9abc_def1);
    let mut table = random_table(&mut rng, 512); // jumps have 9 bits
    table.resize(2 * 4096, (0, 0));
    let load = table_command(&table);
    let mut cmd = vec![0, 0x10, 0, 0];
    cmd.extend((0..1200).map(|_| rng.byte()));
    let (used, pixels) = reference_comp(&table, 8, &cmd).unwrap();
    let mut second = load[20_000..].to_vec();
    second.extend([0xaf, 0x78]);
    second.extend(&cmd[..used]);
    for workers in [0, 2] {
        let o = run(&[&load[..20_000], &second], workers);
        assert!(o.device.tables_loaded(), "{workers} workers");
        let got: Vec<u16> = o.device.framebuffer()[0x1000..0x1000 + 512].as_chunks::<2>().0.iter().map(|b| u16::from_le_bytes(*b)).collect();
        assert_eq!(got, pixels, "{workers} workers");
    }
}

/// Runs `transfers` through a parallel decoder, waiting after each one (so
/// the workers see tables loaded by the previous ones).
fn run_flushed(transfers: &[&[u8]], workers: usize) -> (Device, ParallelStats) {
    let shared = SharedDevice::new(device());
    let mut par = ParallelDecoder::new(shared.clone(), workers, Arc::new(NoObserver));
    for t in transfers {
        par.submit(t);
        par.flush();
    }
    let stats = par.stats();
    drop(par);
    (shared.into_inner().unwrap(), stats)
}

/// Every command at the last address (0xffffff) with count 0 (256) and its
/// largest overshoot stays inside FB_LEN and the dirty map, with both
/// decoders and with the parallel workers' length checks.
#[test]
fn commands_at_the_last_address_stay_in_bounds() {
    let mut rng = Rng(0xdead_beef_cafe_f00d);
    let table = random_table(&mut rng, 16);
    let load = table_command(&table);
    let top = [0xffu8, 0xff, 0xff];
    let bytes = |n: usize| vec![0xa5u8; n];
    let mut comp = top.to_vec();
    comp.push(0);
    comp.extend((0..1200).map(|_| rng.byte()));
    let (used16, _) = reference_comp(&table, 8, &comp).unwrap();
    let (used8, _) = reference_comp(&table, 0, &comp).unwrap();
    let bodies: Vec<(u8, Vec<u8>)> = vec![
        (0x60, [vec![0], bytes(256)].concat()),
        (0x68, [vec![0], bytes(512)].concat()),
        (0x61, vec![0, 255, 0x11, 0, 0x22]),             // 255 + 256 pixels
        (0x69, vec![0, 255, 0x12, 0x34, 0, 0x56, 0x78]), // 255 + 256 pixels
        (0x62, vec![0, 0xff, 0xff, 0xfe]),               // from 0xfffffe
        (0x6a, vec![0, 0xff, 0xff, 0xfe]),
        (0x63, [vec![0, 255], bytes(255), vec![0, 0], bytes(256)].concat()), // 255, no repeat, 256
        (0x6b, [vec![0, 255], bytes(510), vec![0, 0], bytes(512)].concat()),
        (0x78, comp[3..used16].to_vec()),
        (0x70, comp[3..used8].to_vec()),
    ];
    let mut s = Vec::new();
    for (c, body) in &bodies {
        s.extend([0xaf, *c]);
        s.extend(top);
        s.extend(body);
    }
    let mut whole = device();
    assert_eq!(whole.process(&load), load.len());
    assert_eq!(whole.process(&s), s.len());
    assert_eq!(whole.take_events().errors, 0);
    // Fill16 and RLX16 (up to 1022 bytes) are marked 512 + 512 bytes from 0xffffff.
    assert_eq!(marked(whole.dirty()).2, (0xff_ffff + 1024 - 1) / 64);
    assert!(marked(whole.dirty()).2 < FB_LEN / 64);
    let seq = run(&[&load, &s], 0).device;
    let (par, stats) = run_flushed(&[&load, &s], 2);
    assert_eq!(stats.ahead, 1, "decoded ahead");
    for d in [&seq, &par] {
        assert!(d.framebuffer() == whole.framebuffer());
        assert_eq!(d.dirty().bits(), whole.dirty().bits());
    }
}

/// A transfer whose Comp16 pixels would exceed the workers' arena cap (every
/// input bit emits a pixel) is applied on the commit thread, with the same
/// framebuffer as the sequential decoder.
#[test]
fn transfer_past_the_arena_cap_is_applied_whole() {
    let load = table_command(&[(1, 0), (3, 0)].repeat(16));
    let mut big = Vec::new();
    let mut rng = Rng(42);
    for i in 0..20_000usize {
        let a = (i * 514) & 0xff_ffff;
        big.extend([0xaf, 0x78, (a >> 16) as u8, (a >> 8) as u8, a as u8, 0]);
        big.extend((0..32).map(|_| rng.byte()));
    }
    let small = &big[..38 * 100];
    let (par, stats) = run_flushed(&[&load, small, &big], 3);
    assert_eq!(stats.ahead, 1, "only the small transfer is decoded ahead");
    assert!(par.framebuffer() == run(&[&load, small, &big], 0).device.framebuffer());
}

/// The 40 MB Windows scroll recording (set DL_RECORDING to its path):
/// the first 8 bytes of the SHA-256 of the whole device memory must equal the
/// reference value (default: the one of that recording).
#[test]
fn recording_hash_matches_reference() {
    let Ok(path) = std::env::var("DL_RECORDING") else {
        eprintln!("DL_RECORDING not set, skipped");
        return;
    };
    let expected = std::env::var("DL_RECORDING_SHA256").unwrap_or_else(|_| "009A284BC921B943".into());
    let data = std::fs::read(path).unwrap();
    let transfers: Vec<&[u8]> = replay::transfers(&data).map(|t| t.data).collect();
    for workers in [0, 3] {
        let o = run(&transfers, workers);
        let hash = sha256_prefix(o.device.framebuffer());
        assert_eq!(hash, expected, "{workers} workers");
    }
}

fn sha256_prefix(b: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    Sha256::digest(b).iter().take(8).map(|x| format!("{x:02X}")).collect()
}

#[test]
fn edid_default_fields() {
    let b = Edid::default().bytes();
    assert_eq!(&b[18..21], &[1, 3, 0x80]);
    assert_eq!(&b[38..54], &[1; 16]);
}
