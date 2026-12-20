//! The uncompressed DisplayLink commands. Each function gets
//! the stream after the 2-byte command header and returns how many bytes the
//! command takes, or 0 if it is incomplete (it may have written part of its
//! pixels already).
//!
//! Every target and source starts at a 24-bit address and covers at most 511
//! pixels (a run or fill can overshoot its count by up to 255), so with
//! [`crate::FB_LEN`] (16 MiB plus 4096 bytes of slack) the slice indexing
//! below never goes out of range.

pub use dldecode::headers::*;
pub(crate) use dldecode::wrap256;

#[inline(always)]
pub(crate) fn u24be(s: &[u8]) -> usize {
    ((s[0] as usize) << 16) | ((s[1] as usize) << 8) | s[2] as usize
}

/// Big-endian RGB565 from the stream to little-endian in the framebuffer.
#[inline(always)]
fn copy_be_to_le(dst: &mut [u8], src: &[u8]) {
    for (d, s) in dst.as_chunks_mut::<2>().0.iter_mut().zip(src.as_chunks::<2>().0) {
        d[0] = s[1];
        d[1] = s[0];
    }
}

/// `target: u24be, count: u8 (0 = 256), count bytes`.
pub fn write8(fb: &mut [u8], s: &[u8]) -> usize {
    if s.len() < 5 {
        return 0;
    }
    let addr = u24be(s);
    let n = wrap256(s[3]);
    if s.len() - 4 < n {
        return 0;
    }
    fb[addr..addr + n].copy_from_slice(&s[4..4 + n]);
    4 + n
}

/// `target: u24be, count: u8, count RGB565 big-endian pixels`.
pub fn write16(fb: &mut [u8], s: &[u8]) -> usize {
    if s.len() < 5 {
        return 0;
    }
    let addr = u24be(s);
    let n = wrap256(s[3]);
    if s.len() - 4 < n * 2 {
        return 0;
    }
    copy_be_to_le(&mut fb[addr..addr + n * 2], &s[4..4 + n * 2]);
    4 + n * 2
}

/// `target: u24be, total: u8, {count: u8, value: u8}` until total is drawn.
pub fn fill8(fb: &mut [u8], s: &[u8]) -> usize {
    if s.len() < 6 {
        return 0;
    }
    let mut fbp = u24be(s);
    let mut total = wrap256(s[3]) as i32;
    let mut p = 4;
    loop {
        if s.len() - p < 2 {
            return 0;
        }
        let n = wrap256(s[p]);
        fb[fbp..fbp + n].fill(s[p + 1]);
        p += 2;
        fbp += n;
        total -= n as i32;
        if total <= 0 {
            return p;
        }
    }
}

/// `target: u24be, total: u8, {count: u8, value: u16}` until total is drawn.
/// The value is RGB565 big-endian like every other 16-bit pixel of the
/// stream: the 0xaf 0x69 colour comes high byte first, like the pixels of
/// 0xaf 0x68 writes.
pub fn fill16(fb: &mut [u8], s: &[u8]) -> usize {
    if s.len() < 7 {
        return 0;
    }
    let mut fbp = u24be(s);
    let mut total = wrap256(s[3]) as i32;
    let mut p = 4;
    loop {
        if s.len() - p < 3 {
            return 0;
        }
        let n = wrap256(s[p]);
        let v = [s[p + 2], s[p + 1]];
        fb[fbp..fbp + n * 2].as_chunks_mut::<2>().0.fill(v);
        p += 3;
        fbp += n * 2;
        total -= n as i32;
        if total <= 0 {
            return p;
        }
    }
}

/// `target: u24be, count: u8, source: u24be`, `bpp` bytes per pixel; the
/// ranges may overlap (memmove).
pub fn copy(fb: &mut [u8], s: &[u8], bpp: usize) -> usize {
    if s.len() < 7 {
        return 0;
    }
    let target = u24be(s);
    let count = wrap256(s[3]) * bpp;
    let source = u24be(&s[4..]);
    if target != source {
        fb.copy_within(source..source + count, target);
    }
    7
}

/// `target: u24be, total: u8, {count: u8, count bytes, repeat: u8}` until
/// total is drawn; the repeat (of the last byte) is omitted when the chunk
/// completes the total.
pub fn rlx8(fb: &mut [u8], s: &[u8]) -> usize {
    let end = s.len();
    if end < 6 {
        return 0;
    }
    let mut fbp = u24be(s);
    let mut total = wrap256(s[3]) as i32;
    let mut p = 4;
    loop {
        if end - p < 2 {
            return 0;
        }
        let n = wrap256(s[p]);
        p += 1;
        if end - p < n {
            return 0;
        }
        fb[fbp..fbp + n].copy_from_slice(&s[p..p + n]);
        p += n;
        fbp += n;
        total -= n as i32;
        if total > 0 {
            if p >= end {
                return 0;
            }
            let repeat = s[p] as usize;
            p += 1;
            if repeat > 0 {
                fb[fbp..fbp + repeat].fill(s[p - 2]);
                fbp += repeat;
                total -= repeat as i32;
            }
        }
        if total <= 0 {
            return p;
        }
    }
}

/// Like [`rlx8`] with RGB565 big-endian pixels; the repeat copies the last
/// pixel.
pub fn rlx16(fb: &mut [u8], s: &[u8]) -> usize {
    let end = s.len();
    if end < 7 {
        return 0;
    }
    let mut fbp = u24be(s);
    let mut total = wrap256(s[3]) as i32;
    let mut p = 4;
    loop {
        let n = wrap256(s[p]);
        p += 1;
        if p + n * 2 > end {
            break;
        }
        copy_be_to_le(&mut fb[fbp..fbp + n * 2], &s[p..p + n * 2]);
        let last = [s[p + n * 2 - 1], s[p + n * 2 - 2]];
        p += n * 2;
        fbp += n * 2;
        total -= n as i32;
        if total <= 0 || p >= end {
            break;
        }
        let repeat = s[p] as usize;
        p += 1;
        if repeat > 0 {
            fb[fbp..fbp + repeat * 2].as_chunks_mut::<2>().0.fill(last);
            fbp += repeat * 2;
            total -= repeat as i32;
            if total <= 0 {
                break;
            }
        }
        if p >= end {
            break;
        }
    }
    if total > 0 { 0 } else { p }
}

/// A parsed LoadDecompTable command.
pub(crate) struct LoadedTable {
    /// (color, jump) of both branches of every node.
    pub entries: Vec<(u16, u16)>,
    pub consumed: usize,
    /// The 4-byte header was not the known `26 38 71 cd` (only worth a log).
    pub unknown_header: bool,
}

/// Why a command could not be decoded; the rest of the transfer is dropped.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DecodeError {
    /// A command header the decoder does not know (at this offset of the stream).
    UnknownCommand { header: u16, offset: usize },
    /// A Comp16 or Comp8 command before any LoadDecompTable.
    NoTables { offset: usize },
    /// A LoadDecompTable with a length outside 16..=4096 or a jump past the table.
    BadTable { offset: usize },
}

impl std::fmt::Display for DecodeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            DecodeError::UnknownCommand { header, offset } => {
                write!(f, "unknown command header {:02x} {:02x} at {offset}", header & 0xff, header >> 8)
            }
            DecodeError::NoTables { offset } => write!(f, "compressed write before any decompression table at {offset}"),
            DecodeError::BadTable { offset } => write!(f, "invalid decompression table at {offset}"),
        }
    }
}

impl std::error::Error for DecodeError {}

/// `header: 26 38 71 cd, padding: u16, length: u16be, length * 9-byte nodes`
/// (two branches each: color u16be, then 9-bit jumps split over the bytes).
/// `Ok(None)` if incomplete, `Err` if invalid.
pub(crate) fn parse_table(s: &[u8]) -> Result<Option<LoadedTable>, ()> {
    if s.len() < 8 {
        return Ok(None);
    }
    let unknown_header = u32::from_le_bytes([s[0], s[1], s[2], s[3]]) != 0xcd71_3826;
    let length = u16::from_be_bytes([s[6], s[7]]) as usize;
    if !(16..=4096).contains(&length) {
        return Err(());
    }
    if s.len() - 8 < length * 9 {
        return Ok(None);
    }
    let mut entries = Vec::with_capacity(length * 2);
    for b in s[8..8 + length * 9].as_chunks::<9>().0 {
        let color_a = u16::from_be_bytes([b[0], b[1]]);
        let jump_a = (((b[3] & 0x1f) as u16) << 4) | (b[4] >> 4) as u16;
        let color_b = u16::from_be_bytes([b[5], b[6]]);
        let jump_b = (((b[8] & 0x1f) as u16) << 4) | (b[4] & 0xf) as u16;
        if jump_a as usize >= length || jump_b as usize >= length {
            return Err(());
        }
        entries.push((color_a, jump_a));
        entries.push((color_b, jump_b));
    }
    Ok(Some(LoadedTable { entries, consumed: 8 + length * 9, unknown_header }))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fb() -> Vec<u8> {
        vec![0xee; 4096]
    }

    #[test]
    fn write8_and_16() {
        let mut f = fb();
        assert_eq!(write8(&mut f, &[0, 0, 16, 3, 1, 2]), 0); // incomplete
        assert_eq!(write8(&mut f, &[0, 0, 16, 3, 1, 2, 3, 9]), 7);
        assert_eq!(&f[15..20], &[0xee, 1, 2, 3, 0xee]);
        assert_eq!(write8(&mut f, &[0, 0, 0, 0]), 0);
        let mut s = vec![0, 0, 0, 0];
        s.extend(std::iter::repeat_n(7u8, 256));
        assert_eq!(write8(&mut f, &s), 260);
        assert!(f[..256].iter().all(|&b| b == 7) && f[256] == 0xee);

        let mut f = fb();
        assert_eq!(write16(&mut f, &[0, 0, 2, 2, 0x12, 0x34, 0x56]), 0);
        assert_eq!(write16(&mut f, &[0, 0, 2, 2, 0x12, 0x34, 0x56, 0x78]), 8);
        assert_eq!(&f[0..7], &[0xee, 0xee, 0x34, 0x12, 0x78, 0x56, 0xee]);
    }

    #[test]
    fn fills() {
        let mut f = fb();
        // total 5: 3 x 0xaa, then 4 x 0xbb (the last run overshoots by 2).
        assert_eq!(fill8(&mut f, &[0, 0, 1, 5, 3, 0xaa, 4, 0xbb, 9]), 8);
        assert_eq!(&f[0..10], &[0xee, 0xaa, 0xaa, 0xaa, 0xbb, 0xbb, 0xbb, 0xbb, 0xee, 0xee]);
        assert_eq!(fill8(&mut f, &[0, 0, 1, 5, 3, 0xaa, 4]), 0);

        let mut f = fb();
        assert_eq!(fill16(&mut f, &[0, 0, 0, 3, 2, 0x12, 0x34, 1, 0x56, 0x78]), 10);
        assert_eq!(&f[0..8], &[0x34, 0x12, 0x34, 0x12, 0x78, 0x56, 0xee, 0xee]);
        assert_eq!(fill16(&mut f, &[0, 0, 0, 3, 2, 0x12, 0x34, 1, 0x56]), 0);
        assert_eq!(fill16(&mut f, &[0, 0, 0, 3, 2, 0x12]), 0);
    }

    #[test]
    fn copies() {
        let mut f: Vec<u8> = (0..=255).cycle().take(4096).collect();
        assert_eq!(copy(&mut f, &[0, 0, 2, 4, 0, 0, 0], 1), 7);
        assert_eq!(&f[0..8], &[0, 1, 0, 1, 2, 3, 6, 7]);
        assert_eq!(copy(&mut f, &[0, 0, 2, 4, 0, 0], 1), 0);
        let mut f: Vec<u8> = (0..=255).cycle().take(4096).collect();
        assert_eq!(copy(&mut f, &[0, 0, 0, 2, 0, 0, 2], 2), 7);
        assert_eq!(&f[0..8], &[2, 3, 4, 5, 4, 5, 6, 7]);
        // Same source and target: nothing to do.
        assert_eq!(copy(&mut f, &[0, 0, 0, 0, 0, 0, 0], 2), 7);
    }

    #[test]
    fn rlx8_runs() {
        let mut f = fb();
        // total 6: 2 literal bytes, repeat the last 3 times, then 1 literal.
        let s = [0, 0, 0, 6, 2, 1, 2, 3, 1, 9, 0xff];
        assert_eq!(rlx8(&mut f, &s), 10);
        assert_eq!(&f[0..7], &[1, 2, 2, 2, 2, 9, 0xee]);
        for cut in 4..10 {
            assert_eq!(rlx8(&mut fb(), &s[..cut]), 0, "cut {cut}");
        }
    }

    #[test]
    fn rlx16_runs() {
        let mut f = fb();
        // total 4: 1 pixel 0x1234, repeat 2, then 1 pixel 0x5678.
        let s = [0, 0, 0, 4, 1, 0x12, 0x34, 2, 1, 0x56, 0x78, 0xff];
        assert_eq!(rlx16(&mut f, &s), 11);
        assert_eq!(&f[0..10], &[0x34, 0x12, 0x34, 0x12, 0x34, 0x12, 0x78, 0x56, 0xee, 0xee]);
        for cut in 4..11 {
            assert_eq!(rlx16(&mut fb(), &s[..cut]), 0, "cut {cut}");
        }
        // The chunk completes the total: no repeat byte.
        assert_eq!(rlx16(&mut fb(), &[0, 0, 0, 1, 1, 0x12, 0x34]), 7);
    }

    #[test]
    fn table_parse() {
        let mut s = vec![0x26, 0x38, 0x71, 0xcd, 0, 0, 0, 16];
        for i in 0..16u8 {
            // color A = i, jump A = (i + 1) % 16, color B = 0x100 + i, jump B = 0x0f.
            let ja = ((i + 1) % 16) as u16;
            let jb = 0x0fu16;
            s.extend([0, i, 0, (ja >> 4) as u8, ((ja as u8 & 0xf) << 4) | (jb as u8 & 0xf), 1, i, 0, (jb >> 4) as u8]);
        }
        assert!(matches!(parse_table(&s[..s.len() - 1]), Ok(None)));
        let t = parse_table(&s).unwrap().unwrap();
        assert_eq!(t.consumed, 8 + 16 * 9);
        assert!(!t.unknown_header);
        assert_eq!(t.entries[0], (0, 1));
        assert_eq!(t.entries[1], (0x100, 15));
        assert_eq!(t.entries[31], (0x10f, 15));
        let mut bad = s.clone();
        bad[7] = 15;
        assert!(parse_table(&bad).is_err());
        let mut bad = s.clone();
        bad[8 + 3] = 0x01; // jump A = 16 + ...
        assert!(parse_table(&bad).is_err());
    }
}
