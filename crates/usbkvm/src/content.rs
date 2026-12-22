//! The part of the screen the host draws its desktop in.
//!
//! When Windows duplicates a main display of another shape onto UsbKVM (a 4:3 desktop on its
//! 16:9 screen, say), it scales the desktop to fit and pads the rest with pure black bars. The
//! absolute mouse covers the desktop, not the bars, so pointer positions are mapped into this
//! area (`hid`), and the display check probes inside it (`mirror`).

use crate::backend::Rect;

/// Shapes a desktop has (width, height): content with black edges in any other shape is
/// taken as it is, not as bars.
const ASPECTS: [(usize, usize); 7] = [(4, 3), (5, 4), (16, 10), (3, 2), (16, 9), (21, 9), (64, 27)];

/// Bars on the two sides of one axis differ by at most this many pixels (rounding of the
/// centred desktop).
pub const BAR_SLACK: usize = 2;

/// Whether all of these pixels are pure black.
pub fn is_black(pixels: &[u16]) -> bool {
    // Whole chunks, so that they are compared as vectors.
    pixels.chunks(256).all(|chunk| chunk.iter().fold(0, |bits, &p| bits | p) == 0)
}

/// The black columns at the left and at the right of a frame, up to half its width each. Row
/// by row: a walk down a column would load a new cache line for every pixel, with the frame
/// lock held.
fn black_columns(pixels: &[u16], width: usize) -> (usize, usize) {
    let (mut left, mut right) = (width / 2, width / 2);
    for row in pixels.chunks_exact(width) {
        if !is_black(&row[..left]) {
            left = row.iter().take_while(|&&p| p == 0).count();
        }
        if !is_black(&row[width - right..]) {
            right = row.iter().rev().take_while(|&&p| p == 0).count();
        }
        if left + right == 0 {
            break;
        }
    }
    (left, right)
}

/// The area of an RGB565 frame (stride = `width`) inside its pure black bars: two bars of
/// about the same size on opposite sides, around content of a desktop's shape. The whole frame
/// when there are none, or when nearly all of it is black (nothing to go by).
pub fn content_rect(pixels: &[u16], width: u32, height: u32) -> Rect {
    let full = Rect { x: 0, y: 0, width, height };
    let (w, h) = (width as usize, height as usize);
    if w < 2 || h < 2 || pixels.len() < w * h {
        return full;
    }
    let (left, right) = black_columns(&pixels[..w * h], w);
    if left == w / 2 {
        return full;
    }
    let row_black = |y: usize| is_black(&pixels[y * w..(y + 1) * w]);
    let top = (0..h / 2).take_while(|&y| row_black(y)).count();
    let bottom = (0..h / 2).take_while(|&i| row_black(h - 1 - i)).count();

    let pair = |a: usize, b: usize| if a.abs_diff(b) <= BAR_SLACK { (a, b) } else { (0, 0) };
    let (left, right) = pair(left, right);
    let (top, bottom) = pair(top, bottom);
    // Windows pads one axis: black rows at the top and bottom of a pillarboxed desktop are
    // content. Each axis alone first, then both (a desktop centred without scaling).
    for (l, r, t, b) in [(left, right, 0, 0), (0, 0, top, bottom), (left, right, top, bottom)] {
        if l + r + t + b == 0 {
            continue;
        }
        let (cw, ch) = (w - l - r, h - t - b);
        if ASPECTS.iter().any(|&(a, b)| (cw * b).abs_diff(ch * a) * 200 <= ch * a) {
            return Rect { x: l as u32, y: t as u32, width: cw as u32, height: ch as u32 };
        }
    }
    full
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A `w`x`h` frame with gray content in `content` and black elsewhere.
    fn frame(w: u32, h: u32, content: Rect) -> Vec<u16> {
        let mut pixels = vec![0u16; (w * h) as usize];
        for y in content.y..content.y + content.height {
            for x in content.x..content.x + content.width {
                pixels[(y * w + x) as usize] = 0x8410;
            }
        }
        pixels
    }

    fn rect(x: u32, y: u32, width: u32, height: u32) -> Rect {
        Rect { x, y, width, height }
    }

    #[test]
    fn pillarbox_of_a_4_3_desktop() {
        // 1024x768 duplicated onto 1600x900, as Windows does it.
        let content = rect(200, 0, 1200, 900);
        assert_eq!(content_rect(&frame(1600, 900, content), 1600, 900), content);
    }

    #[test]
    fn pillarbox_of_a_5_4_desktop_with_uneven_bars() {
        let content = rect(237, 0, 1125, 900);
        assert_eq!(content_rect(&frame(1600, 900, content), 1600, 900), content);
    }

    #[test]
    fn letterbox_of_a_16_10_desktop() {
        // 1920x1200 onto 1920x1080 would be pillarboxed; a 16:10 screen shows a 16:9 desktop
        // letterboxed.
        let content = rect(0, 60, 1920, 1080);
        assert_eq!(content_rect(&frame(1920, 1200, content), 1920, 1200), content);
    }

    #[test]
    fn black_rows_inside_a_pillarboxed_desktop_are_content() {
        let mut pixels = frame(1600, 900, rect(200, 0, 1200, 900));
        for x in 200..1400 {
            pixels[x] = 0;
            pixels[899 * 1600 + x] = 0;
        }
        assert_eq!(content_rect(&pixels, 1600, 900), rect(200, 0, 1200, 900));
    }

    #[test]
    fn no_bars_is_the_whole_frame() {
        let full = rect(0, 0, 1600, 900);
        assert_eq!(content_rect(&frame(1600, 900, full), 1600, 900), full);
    }

    #[test]
    fn a_black_frame_is_the_whole_frame() {
        assert_eq!(content_rect(&vec![0; 1600 * 900], 1600, 900), rect(0, 0, 1600, 900));
    }

    #[test]
    fn black_on_one_side_only_is_content() {
        let pixels = frame(1600, 900, rect(300, 0, 1300, 900));
        assert_eq!(content_rect(&pixels, 1600, 900), rect(0, 0, 1600, 900));
    }

    #[test]
    fn black_edges_around_content_of_no_desktop_shape_are_content() {
        // A dark window edge, not bars: 1000x900 is no desktop's shape.
        let pixels = frame(1600, 900, rect(300, 0, 1000, 900));
        assert_eq!(content_rect(&pixels, 1600, 900), rect(0, 0, 1600, 900));
    }

    #[test]
    fn black_columns_end_at_the_first_pixel_of_any_row() {
        let (w, h) = (161usize, 90usize);
        let mut random = 1u32;
        let mut next = |limit: usize| {
            random = random.wrapping_mul(1664525).wrapping_add(1013904223);
            (random >> 8) as usize % limit
        };
        for pixels_drawn in (0..500).map(|i| i % 8) {
            let mut pixels = vec![0u16; w * h];
            for _ in 0..pixels_drawn {
                pixels[next(h) * w + next(w)] = 1 << next(16);
            }
            let column_black = |x: usize| (0..h).all(|y| pixels[y * w + x] == 0);
            let left = (0..w / 2).take_while(|&x| column_black(x)).count();
            let right = (0..w / 2).take_while(|&i| column_black(w - 1 - i)).count();
            assert_eq!(black_columns(&pixels, w), (left, right));
        }
    }

    #[test]
    fn short_buffers_and_tiny_frames_are_the_whole_frame() {
        assert_eq!(content_rect(&[], 1600, 900), rect(0, 0, 1600, 900));
        assert_eq!(content_rect(&[0], 1, 1), rect(0, 0, 1, 1));
    }
}
