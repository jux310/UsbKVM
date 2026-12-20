//! A frame source for tests and benchmarks: an RGB565 plane in a byte address space
//! with a written-chunk map like the DisplayLink decoder's (`displaylink::DirtyMap`).

use crate::source::{CHUNK_BYTES, ChunkMap, Frame16, FrameSource, Written};

pub struct SyntheticSource {
    pub width: usize,
    pub height: usize,
    pub stride: usize,
    pub base: usize,
    pub memory: Vec<u16>,
    pub bits: Vec<u64>,
    pub first: usize,
    pub end: usize,
    pub all: bool,
    pub valid: bool,
}

impl SyntheticSource {
    pub fn new(width: usize, height: usize, stride: usize, base: usize) -> SyntheticSource {
        let bytes = base + stride * height * 2 + 4096;
        let words = bytes.div_ceil(crate::source::WORD_BYTES);
        SyntheticSource { width, height, stride, base, memory: vec![0; bytes / 2], bits: vec![0; words], first: words, end: 0, all: true, valid: true }
    }

    /// Marks `len` bytes from byte address `start` as written.
    pub fn mark_written(&mut self, start: usize, len: usize) {
        if len == 0 {
            return;
        }
        let first = start / CHUNK_BYTES;
        let last = (start + len - 1) / CHUNK_BYTES;
        for chunk in first..=last {
            self.bits[chunk / 64] |= 1 << (chunk % 64);
        }
        self.first = self.first.min(first / 64);
        self.end = self.end.max(last / 64 + 1);
    }

    /// Fills a rectangle like a decoder command, marking the bytes written.
    pub fn fill(&mut self, x: usize, y: usize, w: usize, h: usize, color: u16) {
        for row in y..y + h {
            let at = self.base / 2 + row * self.stride + x;
            self.memory[at..at + w].fill(color);
            self.mark_written(self.base + (row * self.stride + x) * 2, w * 2);
        }
    }

    /// Writes pixels without marking them (a decoder bug the check catches).
    pub fn poke(&mut self, x: usize, y: usize, color: u16) {
        self.memory[self.base / 2 + y * self.stride + x] = color;
    }

    pub fn pixel(&self, x: usize, y: usize) -> u16 {
        self.memory[self.base / 2 + y * self.stride + x]
    }
}

impl FrameSource for SyntheticSource {
    fn frame16(&self) -> Option<Frame16<'_>> {
        self.valid.then(|| Frame16 {
            width: self.width,
            height: self.height,
            stride: self.stride,
            pixels: &self.memory[self.base / 2..],
            base_offset: self.base,
        })
    }

    fn written(&self) -> Written<'_> {
        if self.all { Written::All } else { Written::Chunks(ChunkMap { bits: &self.bits, first_word: self.first, end_word: self.end }) }
    }

    fn clear_written(&mut self) {
        let (first, end) = (self.first, self.end);
        if end > first {
            self.bits[first..end].fill(0);
        }
        self.first = self.bits.len();
        self.end = 0;
        self.all = false;
    }

    fn mark_all_written(&mut self) {
        self.all = true;
    }
}
