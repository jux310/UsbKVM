//! Framebuffer bytes written since the publisher last read them
//! one bit per 64 bytes of the device address space.

/// Bytes per bit (log2).
pub const CHUNK_SHIFT: u32 = 6;
/// Bytes per bit.
pub const CHUNK_BYTES: usize = 1 << CHUNK_SHIFT;
/// Bytes per 64-bit word of the map.
pub const WORD_BYTES: usize = 64 * CHUNK_BYTES;

/// Written ranges, with the range of words that may hold set bits and the
/// "everything changed" flag.
///
/// The decoder marks every command's target range (also of incomplete
/// commands, which may have written part of it); the publisher diffs only
/// those parts of the screen, or everything when [`DirtyMap::all`] is set.
#[derive(Clone, Debug)]
pub struct DirtyMap {
    bits: Vec<u64>,
    /// First word with set bits (`words()` when empty).
    first: usize,
    /// One past the last word with set bits (0 when empty).
    end: usize,
    all: bool,
}

impl DirtyMap {
    /// A map for `address_bytes` bytes, starting with [`DirtyMap::all`] set.
    pub fn new(address_bytes: usize) -> Self {
        let words = address_bytes.div_ceil(WORD_BYTES);
        DirtyMap { bits: vec![0; words], first: words, end: 0, all: true }
    }

    /// Number of bit words (each covers [`WORD_BYTES`] bytes).
    pub fn words(&self) -> usize {
        self.bits.len()
    }

    /// Everything must be treated as changed: set at start, when the screen
    /// geometry or the decompression tables change, and by the publisher when
    /// it could not read the frame.
    pub fn all(&self) -> bool {
        self.all
    }

    pub fn set_all(&mut self, all: bool) {
        self.all = all;
    }

    /// No marks (says nothing about [`DirtyMap::all`]).
    pub fn is_empty(&self) -> bool {
        self.end <= self.first
    }

    pub fn first_word(&self) -> usize {
        self.first.min(self.words())
    }

    pub fn end_word(&self) -> usize {
        self.end.min(self.words())
    }

    /// The bit words: bit `b` of word `w` covers bytes
    /// `((w * 64 + b) << CHUNK_SHIFT) ..` plus [`CHUNK_BYTES`].
    pub fn bits(&self) -> &[u64] {
        &self.bits
    }

    /// Marks `len` bytes from `start`, clamped to the map.
    #[inline]
    pub fn mark(&mut self, start: usize, len: usize) {
        if len == 0 {
            return;
        }
        let first = start >> CHUNK_SHIFT;
        let last = ((start + len - 1) >> CHUNK_SHIFT).min(self.words() * 64 - 1);
        if first > last {
            return;
        }
        let (w0, w1) = (first >> 6, last >> 6);
        let lo = u64::MAX << (first & 63);
        let hi = u64::MAX >> (63 - (last & 63));
        if w0 == w1 {
            self.bits[w0] |= lo & hi;
        } else {
            self.bits[w0] |= lo;
            self.bits[w0 + 1..w1].fill(u64::MAX);
            self.bits[w1] |= hi;
        }
        self.first = self.first.min(w0);
        self.end = self.end.max(w1 + 1);
    }

    /// Clears the marks (not [`DirtyMap::all`]).
    pub fn clear(&mut self) {
        let (first, end) = (self.first_word(), self.end_word());
        if end > first {
            self.bits[first..end].fill(0);
        }
        self.first = self.words();
        self.end = 0;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mark_and_clear() {
        let mut d = DirtyMap::new(16 * 1024 * 1024 + 4096);
        assert_eq!(d.words(), 4097);
        assert!(d.all() && d.is_empty());
        d.mark(100, 0);
        assert!(d.is_empty());
        d.mark(63, 2); // chunks 0 and 1
        assert_eq!(d.bits()[0], 3);
        assert_eq!((d.first_word(), d.end_word()), (0, 1));
        d.mark(4096 * 3 - 1, 4096 + 2); // last chunk of word 2 to first chunk of word 4
        assert_eq!(d.bits()[2], 1 << 63);
        assert_eq!(d.bits()[3], u64::MAX);
        assert_eq!(d.bits()[4], 1);
        assert_eq!((d.first_word(), d.end_word()), (0, 5));
        // Clamped to the map.
        d.mark(4097 * 4096 - 10, 1000);
        assert_eq!(d.bits()[4096], 1 << 63);
        d.mark(4097 * 4096 + 100, 10);
        assert_eq!(d.end_word(), 4097);
        d.clear();
        assert!(d.is_empty() && d.all());
        assert!(d.bits().iter().all(|&w| w == 0));
    }
}
