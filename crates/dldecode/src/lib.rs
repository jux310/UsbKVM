//! Fast decoding of DisplayLink compressed writes.
//!
//! Comp16 and Comp8 commands are Huffman-like bit streams over the table of a
//! LoadDecompTable command. Looking up one input byte at a time needs a 4 MB
//! table per plane, which does not fit the Cortex-A53's caches. This crate
//! uses nibble tables (512 states x 16 entries x 16 bytes = 128 KB) and NEON
//! stores; the framebuffer is the same as with the byte-table walk (checked by
//! SHA-256 on recorded streams in `crates/displaylink/tests`).
//!
//! - [`Tables::build`]: nibble tables from the (color, jump) pairs of a
//!   LoadDecompTable command.
//! - [`comp16`]: one WriteComp16 command straight into the framebuffer.
//! - [`comp8_skip`]: length of a WriteComp8 command without writing pixels
//!   (only the 16-bit plane is shown).
//! - [`par`]: parallel decoding of whole transfers.

pub mod par;

/// Command headers as little-endian u16 (0xaf, command byte).
pub mod headers {
    pub const SET_REGISTER: u16 = 0x20af;
    pub const WRITE8: u16 = 0x60af;
    pub const WRITE16: u16 = 0x68af;
    pub const FILL8: u16 = 0x61af;
    pub const FILL16: u16 = 0x69af;
    pub const COPY8: u16 = 0x62af;
    pub const COPY16: u16 = 0x6aaf;
    pub const RLX8: u16 = 0x63af;
    pub const RLX16: u16 = 0x6baf;
    pub const COMP8: u16 = 0x70af;
    pub const COMP16: u16 = 0x78af;
    pub const FLUSH: u16 = 0xa0af;
    pub const LOAD_TABLE: u16 = 0xe0af;
    pub const NOOP: u16 = 0xafaf;
    pub const TRAILING_ZERO: u16 = 0xaf00;
    pub const TRAILING_DOUBLE_ZERO: u16 = 0;
}

/// A count byte of the stream: 0 means 256.
#[inline(always)]
pub fn wrap256(v: u8) -> usize {
    if v == 0 { 256 } else { v as usize }
}

/// Comp16 nibble entry: colors produced by 4 input bits (prefix sums from the
/// start of the nibble, the rest filled with the total), count, total delta,
/// and the index of the next nibble's row.
#[derive(Clone, Copy, Default)]
#[repr(C, align(16))]
struct Nib16 {
    c: [u16; 4],
    next: u32,
    delta: u16,
    n: u8,
    _pad: u8,
}

pub struct Tables {
    nib16: Vec<Nib16>,
    /// Comp8 count-only walk: (next row << 3) | colors.
    nib8count: Vec<u32>,
}

impl Tables {
    /// `table` holds (color, jump) for both branches of every node, in the
    /// order LoadDecompTable lists them. Panics unless it has 16 to 4096
    /// nodes and every jump is a node index (what LoadDecompTable allows):
    /// [`comp16`] reads rows from node 8 on without bounds checks.
    pub fn build(table: &[(u16, u16)]) -> Tables {
        let length = table.len() / 2;
        assert!(table.len().is_multiple_of(2) && (16..=4096).contains(&length), "decompression table of {} entries", table.len());
        assert!(table.iter().all(|&(_, jump)| (jump as usize) < length), "decompression table jump out of range");
        let mut nib16 = vec![Nib16::default(); length * 16];
        let mut nib8count = vec![0u32; length * 16];
        for state in 0..length {
            for v in 0..16u32 {
                let mut c = [0u16; 4];
                let (n, next, delta) = walk(table, &mut c, state, 8, v, 4);
                nib16[state * 16 + v as usize] = Nib16 { c, next: next as u32 * 16, delta, n: n as u8, _pad: 0 };
                let mut c8 = [0u16; 4];
                let (n8, next8, _) = walk(table, &mut c8, state, 0, v, 4);
                nib8count[state * 16 + v as usize] = ((next8 as u32 * 16) << 3) | n8 as u32;
            }
        }
        Tables { nib16, nib8count }
    }
}

/// Walks `nbits` input bits from node `ti`, one bit at a time.
fn walk(table: &[(u16, u16)], colors: &mut [u16], mut ti: usize, start: usize, mut bits: u32, nbits: u32) -> (usize, usize, u16) {
    let mut acc: u32 = 0;
    let mut n = 0usize;
    let mut left = nbits;
    loop {
        loop {
            let (color, jump) = table[(ti << 1) + (bits & 1) as usize];
            acc = acc.wrapping_add(color as u32);
            ti = jump as usize;
            bits >>= 1;
            left -= 1;
            if !(ti != 0 && left != 0) {
                break;
            }
        }
        if ti == 0 {
            colors[n] = acc as u16;
            n += 1;
            ti = start;
        }
        if left == 0 {
            break;
        }
    }
    for c in colors[n..].iter_mut() {
        *c = acc as u16;
    }
    (n, ti, acc as u16)
}

#[cfg(target_arch = "aarch64")]
#[inline(always)]
unsafe fn store4(dst: *mut u8, c: &[u16; 4], acc: u16) {
    unsafe {
        use std::arch::aarch64::*;
        vst1_u16(dst as *mut u16, vadd_u16(vld1_u16(c.as_ptr()), vdup_n_u16(acc)));
    }
}

#[cfg(not(target_arch = "aarch64"))]
#[inline(always)]
unsafe fn store4(dst: *mut u8, c: &[u16; 4], acc: u16) {
    for i in 0..4 {
        let v = c[i].wrapping_add(acc).to_le_bytes();
        *dst.add(i * 2) = v[0];
        *dst.add(i * 2 + 1) = v[1];
    }
}

/// One WriteComp16 command. `s` starts after the header. Returns bytes
/// consumed or 0 if the command needs more data.
///
/// # Safety
/// `fb` must cover the 24-bit address range plus 512 pixels plus 16 bytes.
pub unsafe fn comp16(t: &Tables, s: &[u8], fb: *mut u8) -> usize {
    unsafe {
        let end = s.len();
        if end < 5 {
            return 0;
        }
        let mut fbp = ((s[0] as usize) << 16) | ((s[1] as usize) << 8) | s[2] as usize;
        let endb = fbp + wrap256(s[3]) * 2;
        let mut p = 4usize;
        let mut row = 8 * 16usize;
        let mut acc: u16 = 0;
        let tab = t.nib16.as_ptr();
        let sp = s.as_ptr();
        let guard = (fb.add(endb) as *const [u8; 16]).read_unaligned();
        loop {
            let b = *sp.add(p) as usize;
            p += 1;
            let e0 = &*tab.add(row + (b & 15));
            store4(fb.add(fbp), &e0.c, acc);
            fbp += e0.n as usize * 2;
            acc = acc.wrapping_add(e0.delta);
            let e1 = &*tab.add(e0.next as usize + (b >> 4));
            store4(fb.add(fbp), &e1.c, acc);
            fbp += e1.n as usize * 2;
            acc = acc.wrapping_add(e1.delta);
            row = e1.next as usize;
            if fbp >= endb || p >= end {
                break;
            }
        }
        (fb.add(endb) as *mut [u8; 16]).write_unaligned(guard);
        if fbp < endb { 0 } else { p }
    }
}

/// Decodes one WriteComp16 command into `out` instead of the framebuffer
/// (for parallel decoding: workers fill private buffers, one thread copies
/// them in order). Returns (bytes consumed, target address, pixel bytes);
/// consumed is 0 if the command is incomplete. `out` needs the command's
/// pixel bytes plus 16 bytes of slack.
///
/// # Safety
/// `out` must be valid for 512 + 16 bytes.
pub unsafe fn comp16_into(t: &Tables, s: &[u8], out: *mut u8) -> (usize, usize, usize) {
    unsafe {
        let end = s.len();
        if end < 5 {
            return (0, 0, 0);
        }
        let addr = ((s[0] as usize) << 16) | ((s[1] as usize) << 8) | s[2] as usize;
        let endb = wrap256(s[3]) * 2;
        let mut o = 0usize;
        let mut p = 4usize;
        let mut row = 8 * 16usize;
        let mut acc: u16 = 0;
        let tab = t.nib16.as_ptr();
        let sp = s.as_ptr();
        loop {
            let b = *sp.add(p) as usize;
            p += 1;
            let e0 = &*tab.add(row + (b & 15));
            store4(out.add(o), &e0.c, acc);
            o += e0.n as usize * 2;
            acc = acc.wrapping_add(e0.delta);
            let e1 = &*tab.add(e0.next as usize + (b >> 4));
            store4(out.add(o), &e1.c, acc);
            o += e1.n as usize * 2;
            acc = acc.wrapping_add(e1.delta);
            row = e1.next as usize;
            if o >= endb || p >= end {
                break;
            }
        }
        if o < endb { (0, addr, 0) } else { (p, addr, endb) }
    }
}

/// Length of one WriteComp8 command (`s` starts after the header) without
/// writing pixels. Consumes exactly the bytes the full decode would.
pub fn comp8_skip(t: &Tables, s: &[u8]) -> usize {
    let end = s.len();
    if end < 5 {
        return 0;
    }
    let mut remaining = wrap256(s[3]) as u32;
    let mut p = 4usize;
    let mut row = 0usize;
    let tab = &t.nib8count;
    loop {
        let b = s[p] as usize;
        p += 1;
        let e0 = tab[row + (b & 15)];
        let e1 = tab[(e0 >> 3) as usize + (b >> 4)];
        row = (e1 >> 3) as usize;
        remaining = remaining.saturating_sub((e0 & 7) + (e1 & 7));
        if remaining == 0 || p >= end {
            break;
        }
    }
    if remaining > 0 { 0 } else { p }
}
