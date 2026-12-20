//! What the frame publisher reads from the decoder (the DisplayLink device model).
//!
//! The device implements [`FrameSource`]; the daemon shares it as `Arc<Mutex<S>>`
//! between the decoder thread (which holds the lock for each transfer) and the
//! [`Publisher`](crate::Publisher). This crate does not depend on the device crate.

use std::sync::Mutex;

/// log2 of [`CHUNK_BYTES`].
pub const CHUNK_SHIFT: u32 = 6;

/// Granularity of [`ChunkMap`]: one bit per 64 bytes of device memory.
pub const CHUNK_BYTES: usize = 1 << CHUNK_SHIFT;

/// Bytes covered by one word of a [`ChunkMap`] (64 chunks).
pub const WORD_BYTES: usize = 64 * CHUNK_BYTES;

/// The RGB565 (little-endian) plane the host displays.
#[derive(Clone, Copy, Debug)]
pub struct Frame16<'a> {
    /// Visible pixels per line.
    pub width: usize,
    /// Lines.
    pub height: usize,
    /// Pixels from the start of one line to the next (at least `width`).
    pub stride: usize,
    /// At least `(height - 1) * stride + width` pixels.
    pub pixels: &'a [u16],
    /// Byte address of `pixels[0]` in the address space [`Written`] describes.
    pub base_offset: usize,
}

/// The bytes the decoder wrote since the publisher last cleared them
/// ([`FrameSource::clear_written`]).
#[derive(Clone, Copy, Debug)]
pub enum Written<'a> {
    /// Everything must be compared: at start, after a mode or table change, and after
    /// [`FrameSource::mark_all_written`].
    All,
    /// One bit per [`CHUNK_BYTES`] of the device address space.
    Chunks(ChunkMap<'a>),
}

/// A written-chunk bitmap. Bit `b` of `bits[w]` covers bytes
/// `(w * 64 + b) * 64 .. + 64`. Words outside `first_word..end_word` are zero.
#[derive(Clone, Copy, Debug)]
pub struct ChunkMap<'a> {
    pub bits: &'a [u64],
    /// First word that may be non-zero.
    pub first_word: usize,
    /// One past the last word that may be non-zero (`<= first_word` when empty).
    pub end_word: usize,
}

impl ChunkMap<'_> {
    pub fn is_empty(&self) -> bool {
        self.end_word <= self.first_word
    }

    fn first(&self) -> usize {
        self.first_word.min(self.bits.len())
    }

    fn end(&self) -> usize {
        self.end_word.min(self.bits.len())
    }

    /// Dirty chunks in the words overlapping `start_byte..end_byte` (whole words).
    pub fn count_chunks(&self, start_byte: usize, end_byte: usize) -> usize {
        let w0 = (start_byte >> (CHUNK_SHIFT + 6)).max(self.first());
        let w1 = ((end_byte + WORD_BYTES - 1) >> (CHUNK_SHIFT + 6)).min(self.end());
        if w1 <= w0 {
            return 0;
        }
        self.bits[w0..w1].iter().map(|w| w.count_ones() as usize).sum()
    }

    /// Calls `f(start, end)` for every dirty chunk in the words overlapping
    /// `start_byte..end_byte`, in address order.
    pub(crate) fn for_each_chunk(&self, start_byte: usize, end_byte: usize, mut f: impl FnMut(usize, usize)) {
        let w0 = (start_byte >> (CHUNK_SHIFT + 6)).max(self.first());
        let w1 = ((end_byte >> (CHUNK_SHIFT + 6)) + 1).min(self.end());
        for (i, &bits) in self.bits[w0..w1.max(w0)].iter().enumerate() {
            let w = w0 + i;
            let mut word = bits;
            while word != 0 {
                let bit = word.trailing_zeros() as usize;
                word &= word - 1;
                let start = ((w << 6) + bit) << CHUNK_SHIFT;
                f(start, start + CHUNK_BYTES);
            }
        }
    }
}

impl Written<'_> {
    /// Nothing was written.
    pub fn is_empty(&self) -> bool {
        match self {
            Written::All => false,
            Written::Chunks(map) => map.is_empty(),
        }
    }
}

/// The decoder state the publisher reads. Every method is called with the source's
/// mutex held (or from inside [`Publisher::on_frame_sync`](crate::Publisher::on_frame_sync)).
pub trait FrameSource: Send {
    /// The plane on screen, or `None` when the mode is not set up (no publish; the
    /// publisher then calls [`mark_all_written`](Self::mark_all_written)).
    fn frame16(&self) -> Option<Frame16<'_>>;

    /// What was written since the last [`clear_written`](Self::clear_written). Must be
    /// [`Written::All`] after the geometry or the plane's address changed.
    fn written(&self) -> Written<'_>;

    /// Forgets the written marks, including [`Written::All`].
    fn clear_written(&mut self);

    /// Makes the next [`written`](Self::written) return [`Written::All`].
    fn mark_all_written(&mut self);
}

/// The lock the decoder holds for each transfer with the
/// device behind it. Implemented for `Mutex<S>`; a daemon whose device type lives in
/// another crate implements it on a local wrapper that hands out a local view type.
pub trait SourceLock: Send + Sync + 'static {
    /// Locks the device and calls `f` with it.
    fn with_source(&self, f: &mut dyn FnMut(&mut dyn FrameSource));
}

impl<S: FrameSource + 'static> SourceLock for Mutex<S> {
    fn with_source(&self, f: &mut dyn FnMut(&mut dyn FrameSource)) {
        f(&mut *crate::sync::lock(self))
    }
}
