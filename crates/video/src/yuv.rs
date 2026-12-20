//! RGB565 (little-endian) to the YCbCr planes libjpeg-turbo compresses, with the
//! chroma already subsampled, and to RGBX.
//! JFIF full-range BT.601 with 8-bit coefficients; RGB565 channels expand the same way
//! as the RGBX path (r = high 5 bits << 3, g = 6 bits << 2, b = 5 bits << 3).

use crate::jpeg::Subsampling;

/// Whether [`convert`] supports the subsampling (4:4:0 and the others go through RGBX).
pub fn supports(subsampling: Subsampling) -> bool {
    matches!(subsampling, Subsampling::S444 | Subsampling::S422 | Subsampling::S420 | Subsampling::Gray)
}

/// Plane geometry for a width x height image, as libjpeg-turbo expects it: the luma
/// plane is padded to the subsampling factor, chroma planes are luma / factor (0 for
/// grayscale).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PlaneSizes {
    pub luma_width: usize,
    pub luma_height: usize,
    pub chroma_width: usize,
    pub chroma_height: usize,
}

impl PlaneSizes {
    pub fn new(width: usize, height: usize, subsampling: Subsampling) -> PlaneSizes {
        assert!(supports(subsampling), "no YUV planes for {subsampling:?}");
        let horizontal = if matches!(subsampling, Subsampling::S422 | Subsampling::S420) { 2 } else { 1 };
        let vertical = if subsampling == Subsampling::S420 { 2 } else { 1 };
        let luma_width = width.div_ceil(horizontal) * horizontal;
        let luma_height = height.div_ceil(vertical) * vertical;
        let gray = subsampling == Subsampling::Gray;
        PlaneSizes {
            luma_width,
            luma_height,
            chroma_width: if gray { 0 } else { luma_width / horizontal },
            chroma_height: if gray { 0 } else { luma_height / vertical },
        }
    }

    pub fn luma_len(&self) -> usize {
        self.luma_width * self.luma_height
    }

    pub fn chroma_len(&self) -> usize {
        self.chroma_width * self.chroma_height
    }
}

#[inline(always)]
fn unpack(pixel: u16) -> (u32, u32, u32) {
    let p = pixel as u32;
    ((p >> 8) & 0xf8, (p >> 3) & 0xfc, (p << 3) & 0xf8)
}

#[inline(always)]
fn luma(r: u32, g: u32, b: u32) -> u8 {
    ((77 * r + 150 * g + 29 * b + 128) >> 8) as u8
}

// The offsets keep the sums positive for RGB565 inputs (at most 248/252/248).
#[inline(always)]
fn cb(r: u32, g: u32, b: u32) -> u8 {
    ((128 * b + 32896 - 43 * r - 85 * g) >> 8) as u8
}

#[inline(always)]
fn cr(r: u32, g: u32, b: u32) -> u8 {
    ((128 * r + 32896 - 107 * g - 21 * b) >> 8) as u8
}

/// Converts `width` x `height` pixels, `stride` pixels apart, into Y, Cb and Cr planes
/// laid out as [`PlaneSizes`] describes (the padding repeats the last column and row).
#[allow(clippy::too_many_arguments)]
pub fn convert(
    source: &[u16],
    width: usize,
    height: usize,
    stride: usize,
    subsampling: Subsampling,
    y: &mut [u8],
    y_stride: usize,
    cb_plane: &mut [u8],
    cr_plane: &mut [u8],
    chroma_stride: usize,
) {
    let sizes = PlaneSizes::new(width, height, subsampling);
    assert!(width > 0 && height > 0 && stride >= width, "bad geometry");
    assert!(source.len() >= (height - 1) * stride + width, "source too small");
    assert!(y_stride >= sizes.luma_width, "luma stride too small");
    assert!(y.len() >= (sizes.luma_height - 1) * y_stride + sizes.luma_width, "luma plane too small");
    if sizes.chroma_height > 0 {
        let needed = (sizes.chroma_height - 1) * chroma_stride + sizes.chroma_width;
        assert!(chroma_stride >= sizes.chroma_width, "chroma stride too small");
        assert!(cb_plane.len() >= needed && cr_plane.len() >= needed, "chroma plane too small");
    }

    let line = |row: usize| &source[row.min(height - 1) * stride..][..width];
    let lw = sizes.luma_width;
    match subsampling {
        Subsampling::Gray => {
            for row in 0..sizes.luma_height {
                luma_row(line(row), &mut y[row * y_stride..][..lw]);
            }
        }
        Subsampling::S444 => {
            for row in 0..sizes.luma_height {
                let s = line(row);
                let yo = &mut y[row * y_stride..][..width];
                let cbo = &mut cb_plane[row * chroma_stride..][..width];
                let cro = &mut cr_plane[row * chroma_stride..][..width];
                for x in 0..width {
                    let (r, g, b) = unpack(s[x]);
                    yo[x] = luma(r, g, b);
                    cbo[x] = cb(r, g, b);
                    cro[x] = cr(r, g, b);
                }
            }
        }
        Subsampling::S422 => {
            for row in 0..sizes.luma_height {
                let s = line(row);
                let cw = sizes.chroma_width;
                row_422(s, &mut y[row * y_stride..][..lw], &mut cb_plane[row * chroma_stride..][..cw], &mut cr_plane[row * chroma_stride..][..cw]);
            }
        }
        Subsampling::S420 => {
            let cw = sizes.chroma_width;
            for chroma_row in 0..sizes.chroma_height {
                let row = chroma_row * 2;
                let (y0, y1) = y[row * y_stride..].split_at_mut(y_stride);
                row_420(
                    line(row),
                    line(row + 1),
                    &mut y0[..lw],
                    &mut y1[..lw],
                    &mut cb_plane[chroma_row * chroma_stride..][..cw],
                    &mut cr_plane[chroma_row * chroma_stride..][..cw],
                );
            }
        }
        _ => unreachable!(),
    }
}

fn luma_row(s: &[u16], y: &mut [u8]) {
    let width = s.len();
    for (x, out) in y.iter_mut().enumerate() {
        let (r, g, b) = unpack(s[x.min(width - 1)]);
        *out = luma(r, g, b);
    }
}

// Scalar 4:2:2 from pixel `x` (even) on.
fn row_422_from(s: &[u16], mut x: usize, y: &mut [u8], cb_row: &mut [u8], cr_row: &mut [u8]) {
    let width = s.len();
    while x < y.len() {
        let (r0, g0, b0) = unpack(s[x.min(width - 1)]);
        let (r1, g1, b1) = unpack(s[(x + 1).min(width - 1)]);
        y[x] = luma(r0, g0, b0);
        y[x + 1] = luma(r1, g1, b1);
        let (r, g, b) = ((r0 + r1 + 1) >> 1, (g0 + g1 + 1) >> 1, (b0 + b1 + 1) >> 1);
        cb_row[x / 2] = cb(r, g, b);
        cr_row[x / 2] = cr(r, g, b);
        x += 2;
    }
}

// Scalar 4:2:0 from pixel `x` (even) on.
fn row_420_from(s0: &[u16], s1: &[u16], mut x: usize, y0: &mut [u8], y1: &mut [u8], cb_row: &mut [u8], cr_row: &mut [u8]) {
    let width = s0.len();
    while x < y0.len() {
        let xa = x.min(width - 1);
        let xb = (x + 1).min(width - 1);
        let (r00, g00, b00) = unpack(s0[xa]);
        let (r01, g01, b01) = unpack(s0[xb]);
        let (r10, g10, b10) = unpack(s1[xa]);
        let (r11, g11, b11) = unpack(s1[xb]);
        y0[x] = luma(r00, g00, b00);
        y0[x + 1] = luma(r01, g01, b01);
        y1[x] = luma(r10, g10, b10);
        y1[x + 1] = luma(r11, g11, b11);
        let r = (r00 + r01 + r10 + r11 + 2) >> 2;
        let g = (g00 + g01 + g10 + g11 + 2) >> 2;
        let b = (b00 + b01 + b10 + b11 + 2) >> 2;
        cb_row[x / 2] = cb(r, g, b);
        cr_row[x / 2] = cr(r, g, b);
        x += 2;
    }
}

fn row_422(s: &[u16], y: &mut [u8], cb_row: &mut [u8], cr_row: &mut [u8]) {
    #[cfg(target_arch = "aarch64")]
    let x = neon::row_422(s, y, cb_row, cr_row);
    #[cfg(not(target_arch = "aarch64"))]
    let x = 0;
    row_422_from(s, x, y, cb_row, cr_row);
}

fn row_420(s0: &[u16], s1: &[u16], y0: &mut [u8], y1: &mut [u8], cb_row: &mut [u8], cr_row: &mut [u8]) {
    #[cfg(target_arch = "aarch64")]
    let x = neon::row_420(s0, s1, y0, y1, cb_row, cr_row);
    #[cfg(not(target_arch = "aarch64"))]
    let x = 0;
    row_420_from(s0, s1, x, y0, y1, cb_row, cr_row);
}

#[cfg(target_arch = "aarch64")]
mod neon {
    //! 16 pixels per step with 16-bit lanes: the sums stay below 65536 for 8-bit inputs,
    //! and the chroma offsets keep the intermediate values positive.
    use std::arch::aarch64::*;

    #[inline(always)]
    unsafe fn unpack(p: uint16x8_t) -> (uint16x8_t, uint16x8_t, uint16x8_t) {
        unsafe {
            (
                vandq_u16(vshrq_n_u16::<8>(p), vdupq_n_u16(0xf8)),
                vandq_u16(vshrq_n_u16::<3>(p), vdupq_n_u16(0xfc)),
                vandq_u16(vshlq_n_u16::<3>(p), vdupq_n_u16(0xf8)),
            )
        }
    }

    #[inline(always)]
    unsafe fn luma(r: uint16x8_t, g: uint16x8_t, b: uint16x8_t) -> uint8x8_t {
        unsafe {
            let sum = vmlaq_n_u16(vmlaq_n_u16(vmlaq_n_u16(vdupq_n_u16(128), r, 77), g, 150), b, 29);
            vshrn_n_u16::<8>(sum)
        }
    }

    #[inline(always)]
    unsafe fn cb(r: uint16x8_t, g: uint16x8_t, b: uint16x8_t) -> uint8x8_t {
        unsafe {
            let sum = vmlsq_n_u16(vmlsq_n_u16(vaddq_u16(vshlq_n_u16::<7>(b), vdupq_n_u16(32896)), r, 43), g, 85);
            vshrn_n_u16::<8>(sum)
        }
    }

    #[inline(always)]
    unsafe fn cr(r: uint16x8_t, g: uint16x8_t, b: uint16x8_t) -> uint8x8_t {
        unsafe {
            let sum = vmlsq_n_u16(vmlsq_n_u16(vaddq_u16(vshlq_n_u16::<7>(r), vdupq_n_u16(32896)), g, 107), b, 21);
            vshrn_n_u16::<8>(sum)
        }
    }

    /// Converts whole 16-pixel groups; returns the first pixel left for the scalar loop.
    pub(super) fn row_420(s0: &[u16], s1: &[u16], y0: &mut [u8], y1: &mut [u8], cb_row: &mut [u8], cr_row: &mut [u8]) -> usize {
        let width = s0.len();
        assert!(s1.len() >= width && y0.len() >= width && y1.len() >= width);
        assert!(cb_row.len() >= width / 2 && cr_row.len() >= width / 2);
        let mut x = 0;
        // SAFETY: NEON is part of aarch64; every access is below the lengths checked above.
        unsafe {
            let two = vdupq_n_u16(2);
            while x + 16 <= width {
                let (r00, g00, b00) = unpack(vld1q_u16(s0.as_ptr().add(x)));
                let (r01, g01, b01) = unpack(vld1q_u16(s0.as_ptr().add(x + 8)));
                let (r10, g10, b10) = unpack(vld1q_u16(s1.as_ptr().add(x)));
                let (r11, g11, b11) = unpack(vld1q_u16(s1.as_ptr().add(x + 8)));
                vst1q_u8(y0.as_mut_ptr().add(x), vcombine_u8(luma(r00, g00, b00), luma(r01, g01, b01)));
                vst1q_u8(y1.as_mut_ptr().add(x), vcombine_u8(luma(r10, g10, b10), luma(r11, g11, b11)));

                let r = vshrq_n_u16::<2>(vaddq_u16(vaddq_u16(vpaddq_u16(r00, r01), vpaddq_u16(r10, r11)), two));
                let g = vshrq_n_u16::<2>(vaddq_u16(vaddq_u16(vpaddq_u16(g00, g01), vpaddq_u16(g10, g11)), two));
                let b = vshrq_n_u16::<2>(vaddq_u16(vaddq_u16(vpaddq_u16(b00, b01), vpaddq_u16(b10, b11)), two));
                vst1_u8(cb_row.as_mut_ptr().add(x / 2), cb(r, g, b));
                vst1_u8(cr_row.as_mut_ptr().add(x / 2), cr(r, g, b));
                x += 16;
            }
        }
        x
    }

    pub(super) fn row_422(s: &[u16], y: &mut [u8], cb_row: &mut [u8], cr_row: &mut [u8]) -> usize {
        let width = s.len();
        assert!(y.len() >= width && cb_row.len() >= width / 2 && cr_row.len() >= width / 2);
        let mut x = 0;
        // SAFETY: as in row_420.
        unsafe {
            let one = vdupq_n_u16(1);
            while x + 16 <= width {
                let (r0, g0, b0) = unpack(vld1q_u16(s.as_ptr().add(x)));
                let (r1, g1, b1) = unpack(vld1q_u16(s.as_ptr().add(x + 8)));
                vst1q_u8(y.as_mut_ptr().add(x), vcombine_u8(luma(r0, g0, b0), luma(r1, g1, b1)));
                let r = vshrq_n_u16::<1>(vaddq_u16(vpaddq_u16(r0, r1), one));
                let g = vshrq_n_u16::<1>(vaddq_u16(vpaddq_u16(g0, g1), one));
                let b = vshrq_n_u16::<1>(vaddq_u16(vpaddq_u16(b0, b1), one));
                vst1_u8(cb_row.as_mut_ptr().add(x / 2), cb(r, g, b));
                vst1_u8(cr_row.as_mut_ptr().add(x / 2), cr(r, g, b));
                x += 16;
            }
        }
        x
    }
}

/// One RGB565 pixel as RGBX bytes (X = 0).
#[inline(always)]
pub fn rgb565_to_rgbx(pixel: u16) -> [u8; 4] {
    let (r, g, b) = unpack(pixel);
    [r as u8, g as u8, b as u8, 0]
}

/// Converts a row of RGB565 pixels to RGBX (4 bytes per pixel).
pub fn rgb565_row_to_rgbx(source: &[u16], destination: &mut [u8]) {
    let (destination, _) = destination[..source.len() * 4].as_chunks_mut::<4>();
    for (pixel, out) in source.iter().zip(destination) {
        *out = rgb565_to_rgbx(*pixel);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pattern(width: usize, height: usize, stride: usize) -> Vec<u16> {
        let mut seed = 0x9e37_79b9u32;
        let mut px = vec![0xaaaau16; stride * height];
        for y in 0..height {
            for x in 0..width {
                seed ^= seed << 13;
                seed ^= seed >> 17;
                seed ^= seed << 5;
                // Mix random pixels with extremes.
                px[y * stride + x] = match (x + y) % 7 {
                    0 => 0xffff,
                    1 => 0,
                    2 => 0xf800,
                    3 => 0x07e0,
                    4 => 0x001f,
                    _ => seed as u16,
                };
            }
        }
        px
    }

    fn reference(pixel: u16) -> (f64, f64, f64, f64, f64, f64) {
        let (r, g, b) = unpack(pixel);
        let (r, g, b) = (r as f64, g as f64, b as f64);
        (r, g, b, 0.299 * r + 0.587 * g + 0.114 * b, -0.168_736 * r - 0.331_264 * g + 0.5 * b + 128.0, 0.5 * r - 0.418_688 * g - 0.081_312 * b + 128.0)
    }

    #[test]
    fn plane_sizes() {
        assert_eq!(PlaneSizes::new(5, 3, Subsampling::S420), PlaneSizes { luma_width: 6, luma_height: 4, chroma_width: 3, chroma_height: 2 });
        assert_eq!(PlaneSizes::new(5, 3, Subsampling::S422), PlaneSizes { luma_width: 6, luma_height: 3, chroma_width: 3, chroma_height: 3 });
        assert_eq!(PlaneSizes::new(5, 3, Subsampling::S444), PlaneSizes { luma_width: 5, luma_height: 3, chroma_width: 5, chroma_height: 3 });
        assert_eq!(PlaneSizes::new(5, 3, Subsampling::Gray), PlaneSizes { luma_width: 5, luma_height: 3, chroma_width: 0, chroma_height: 0 });
    }

    #[test]
    fn rgbx_matches_bit_formula() {
        for v in 0..=u16::MAX {
            let c = ((u32::from(v) << 19) | ((u32::from(v) << 5) & (0b1111_1100 << 8)) | (u32::from(v) >> 8)) & 0b1111_1000_1111_1100_1111_1000;
            assert_eq!(rgb565_to_rgbx(v), c.to_le_bytes(), "{v:#06x}");
        }
    }

    #[test]
    fn integer_coefficients_close_to_bt601() {
        for v in (0..=u16::MAX).step_by(7) {
            let (r, g, b) = unpack(v);
            let (_, _, _, y, u, w) = reference(v);
            assert!((luma(r, g, b) as f64 - y).abs() <= 1.0, "{v:#06x}");
            assert!((cb(r, g, b) as f64 - u).abs() <= 1.0, "{v:#06x}");
            assert!((cr(r, g, b) as f64 - w).abs() <= 1.0, "{v:#06x}");
        }
        // Extremes stay exact: black, white, pure primaries.
        assert_eq!((luma(0, 0, 0), cb(0, 0, 0), cr(0, 0, 0)), (0, 128, 128));
        let (r, g, b) = unpack(0xffff);
        assert_eq!(luma(r, g, b), 250); // white in RGB565 is 248/252/248
    }

    // Planes against a direct float computation, for every subsampling and odd sizes
    // (exercises the NEON groups, the scalar tails and the padding).
    #[test]
    fn planes_against_reference() {
        for &(width, height) in &[(1, 1), (5, 3), (16, 2), (33, 17), (64, 4), (77, 9)] {
            let stride = width + 3;
            let px = pattern(width, height, stride);
            for sub in [Subsampling::S444, Subsampling::S422, Subsampling::S420, Subsampling::Gray] {
                let s = PlaneSizes::new(width, height, sub);
                let ys = s.luma_width + 1;
                let cs = s.chroma_width + 2;
                let mut y = vec![0u8; ys * s.luma_height];
                let mut u = vec![0u8; cs * s.chroma_height.max(1)];
                let mut v = vec![0u8; cs * s.chroma_height.max(1)];
                convert(&px, width, height, stride, sub, &mut y, ys, &mut u, &mut v, cs);
                let at = |x: usize, row: usize| px[row.min(height - 1) * stride + x.min(width - 1)];
                for row in 0..s.luma_height {
                    for x in 0..s.luma_width {
                        let (_, _, _, ry, _, _) = reference(at(x, row));
                        assert!((y[row * ys + x] as f64 - ry).abs() <= 1.0, "{sub:?} {width}x{height} Y({x},{row})");
                    }
                }
                let (hx, hy) = match sub {
                    Subsampling::S420 => (2, 2),
                    Subsampling::S422 => (2, 1),
                    _ => (1, 1),
                };
                for row in 0..s.chroma_height {
                    for x in 0..s.chroma_width {
                        // Average the block in RGB (rounded like the encoder), then convert.
                        let (mut r, mut g, mut b) = (0u32, 0u32, 0u32);
                        for dy in 0..hy {
                            for dx in 0..hx {
                                let (pr, pg, pb) = unpack(at(x * hx + dx, row * hy + dy));
                                r += pr;
                                g += pg;
                                b += pb;
                            }
                        }
                        let n = (hx * hy) as u32;
                        let (r, g, b) = ((r + n / 2) / n, (g + n / 2) / n, (b + n / 2) / n);
                        assert_eq!(u[row * cs + x], cb(r, g, b), "{sub:?} {width}x{height} Cb({x},{row})");
                        assert_eq!(v[row * cs + x], cr(r, g, b), "{sub:?} {width}x{height} Cr({x},{row})");
                        let (fr, fg, fb) = (r as f64, g as f64, b as f64);
                        let fu = -0.168_736 * fr - 0.331_264 * fg + 0.5 * fb + 128.0;
                        assert!((u[row * cs + x] as f64 - fu).abs() <= 1.0);
                    }
                }
            }
        }
    }

    // The vector path gives exactly the scalar result.
    #[test]
    fn vector_equals_scalar() {
        let (width, height) = (1283, 6);
        let px = pattern(width, height, width);
        for sub in [Subsampling::S422, Subsampling::S420] {
            let s = PlaneSizes::new(width, height, sub);
            let mut y = vec![0u8; s.luma_len()];
            let mut u = vec![0u8; s.chroma_len()];
            let mut v = vec![0u8; s.chroma_len()];
            convert(&px, width, height, width, sub, &mut y, s.luma_width, &mut u, &mut v, s.chroma_width);
            let mut y2 = vec![0u8; s.luma_len()];
            let mut u2 = vec![0u8; s.chroma_len()];
            let mut v2 = vec![0u8; s.chroma_len()];
            let lw = s.luma_width;
            let cw = s.chroma_width;
            if sub == Subsampling::S420 {
                for cr_row in 0..s.chroma_height {
                    let row = cr_row * 2;
                    let (a, b) = y2[row * lw..].split_at_mut(lw);
                    row_420_from(
                        &px[row * width..][..width],
                        &px[(row + 1) * width..][..width],
                        0,
                        a,
                        &mut b[..lw],
                        &mut u2[cr_row * cw..][..cw],
                        &mut v2[cr_row * cw..][..cw],
                    );
                }
            } else {
                for row in 0..height {
                    row_422_from(&px[row * width..][..width], 0, &mut y2[row * lw..][..lw], &mut u2[row * cw..][..cw], &mut v2[row * cw..][..cw]);
                }
            }
            assert_eq!(y, y2, "{sub:?} Y");
            assert_eq!(u, u2, "{sub:?} Cb");
            assert_eq!(v, v2, "{sub:?} Cr");
        }
    }
}
