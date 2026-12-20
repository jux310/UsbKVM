//! Helpers shared by the integration tests.
#![allow(dead_code)]

use displaylink::{Device, DirtyMap, Edid};

pub fn device() -> Device {
    Device::new(&Edid::usbkvm(), 1920, 1080, 1920 * 1080)
}

/// Marked 64-byte chunks: (count, first, last).
pub fn marked(d: &DirtyMap) -> (usize, usize, usize) {
    let chunks: Vec<usize> = (0..d.words() * 64).filter(|&c| d.bits()[c / 64] >> (c % 64) & 1 == 1).collect();
    (chunks.len(), chunks.first().copied().unwrap_or(0), chunks.last().copied().unwrap_or(0))
}

pub struct Rng(pub u64);

impl Rng {
    pub fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
    pub fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }
    pub fn byte(&mut self) -> u8 {
        self.next() as u8
    }
}

/// A random decompression table: (color, jump) for both branches of every node.
pub fn random_table(rng: &mut Rng, length: usize) -> Vec<(u16, u16)> {
    (0..length * 2)
        .map(|_| {
            let jump = if rng.below(10) < 4 { 0 } else { 1 + rng.below(length as u64 - 1) as u16 };
            (rng.next() as u16, jump)
        })
        .collect()
}

/// The LoadDecompTable command for `table`.
pub fn table_command(table: &[(u16, u16)]) -> Vec<u8> {
    let mut s = vec![0xaf, 0xe0, 0x26, 0x38, 0x71, 0xcd, 0, 0];
    s.extend((table.len() as u16 / 2).to_be_bytes());
    for node in table.as_chunks::<2>().0 {
        let ((ca, ja), (cb, jb)) = (node[0], node[1]);
        s.extend(ca.to_be_bytes());
        s.push(0x11); // repeat A, ignored
        s.push(0xe0 | (ja >> 4) as u8); // 3 unknown bits, ignored
        s.push(((ja as u8 & 0xf) << 4) | (jb as u8 & 0xf));
        s.extend(cb.to_be_bytes());
        s.push(0x22);
        s.push(0xa0 | (jb >> 4) as u8);
    }
    s
}

/// The reference table walk, one bit at a time without lookup tables: start
/// at node `root`, add each branch color,
/// a jump to 0 emits the running sum and goes back to `root`. Whole input
/// bytes are consumed until `count` pixels are out. Returns (bytes after the
/// header, pixels), or None if the stream ends first.
pub fn reference_comp(table: &[(u16, u16)], root: usize, s: &[u8]) -> Option<(usize, Vec<u16>)> {
    if s.len() < 5 {
        return None;
    }
    let count = if s[3] == 0 { 256 } else { s[3] as usize };
    let (mut node, mut acc, mut p, mut out) = (root, 0u16, 4, Vec::new());
    loop {
        let b = s[p];
        p += 1;
        for bit in 0..8 {
            let (c, j) = table[node * 2 + ((b >> bit) & 1) as usize];
            acc = acc.wrapping_add(c);
            node = j as usize;
            if node == 0 {
                if out.len() < count {
                    out.push(acc);
                }
                node = root;
            }
        }
        if out.len() >= count {
            return Some((p, out));
        }
        if p >= s.len() {
            return None;
        }
    }
}
