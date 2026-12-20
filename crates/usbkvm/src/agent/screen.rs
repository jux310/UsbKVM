//! Agent screenshots and waits: region copy, area-average
//! downscale, PNG and JPEG encoding, and "changed then settled" waits.

use std::io::Write as _;
use std::time::{Duration, Instant};

use crate::app::App;
use crate::backend::{Rect, Screen};

pub const DEFAULT_QUALITY: i32 = 80;
pub const MIN_IMAGE_WIDTH: i32 = 16;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ImageFormat {
    Jpeg,
    Png,
}

#[derive(Clone, Copy, Debug)]
pub struct ScreenshotOptions {
    pub format: ImageFormat,
    pub quality: i32,
    pub max_width: Option<i32>,
    pub region: Option<AgentRect>,
}

/// A region as the agent API takes it (signed, checked against the screen later).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AgentRect {
    pub x: i32,
    pub y: i32,
    pub width: i32,
    pub height: i32,
}

pub struct Screenshot {
    pub data: Vec<u8>,
    pub format: ImageFormat,
    pub width: i32,
    pub height: i32,
    pub screen_width: i32,
    pub screen_height: i32,
    pub region: AgentRect,
    pub seq: u32,
}

impl Screenshot {
    /// Screenshot pixels per screen pixel.
    pub fn scale(&self) -> f64 {
        self.width as f64 / self.region.width as f64
    }

    pub fn content_type(&self) -> &'static str {
        match self.format {
            ImageFormat::Png => "image/png",
            ImageFormat::Jpeg => "image/jpeg",
        }
    }
}

/// The request was valid JSON but cannot be served (400, or 409 after the actions ran).
#[derive(Debug)]
pub struct AgentRequestError(pub String);

fn is_inside(r: AgentRect, w: i32, h: i32) -> bool {
    r.x >= 0 && r.y >= 0 && r.width > 0 && r.height > 0 && r.x as i64 + r.width as i64 <= w as i64 && r.y as i64 + r.height as i64 <= h as i64
}

/// One capture at a time; the frame lock is only held for the copy. The copy and the encode
/// run on one blocking job that keeps the capture permit, so a request dropped mid-encode
/// does not let another capture start beside it.
pub async fn capture(app: &App, options: &ScreenshotOptions) -> Result<Screenshot, AgentRequestError> {
    app.flush_frame().await;
    let permit = app.capture_lock.clone().lock_owned().await;
    let screen = app.screen.clone();
    let video = app.video.clone();
    let options = *options;
    tokio::task::spawn_blocking(move || {
        let _permit = permit;
        // RGB565 under the frame lock (half the bytes of RGBX); converted outside it.
        let mut copied: Result<(Vec<u16>, i32, i32, AgentRect, u32), AgentRequestError> = Err(AgentRequestError(String::new()));
        screen.with_frame(&mut |pixels, w, h, seq| {
            let (w, h) = (w as i32, h as i32);
            let region = options.region.unwrap_or(AgentRect { x: 0, y: 0, width: w, height: h });
            if !is_inside(region, w, h) {
                copied =
                    Err(AgentRequestError(format!("region {},{},{},{} is outside the {}x{} screen", region.x, region.y, region.width, region.height, w, h)));
                return;
            }
            copied = Ok((copy_region_565(pixels, w as usize, region), w, h, region, seq));
        });
        let (raw, screen_width, screen_height, region, seq) = copied?;

        let (rw, rh) = (region.width as usize, region.height as usize);
        let (width, height, pixels) = match options.max_width {
            Some(max_width) if max_width < region.width => {
                let width = max_width;
                let height = 1.max(((region.height as f64 * width as f64) / region.width as f64).round_ties_even() as i32);
                let pixels = downscale_rows(rw, rh, width as usize, height as usize, |y, line| rgb565_to_rgbx(&raw[y * rw..(y + 1) * rw], line));
                (width, height, pixels)
            }
            _ => {
                let mut pixels = vec![0u8; rw * rh * 4];
                rgb565_to_rgbx(&raw, &mut pixels);
                (region.width, region.height, pixels)
            }
        };
        drop(raw);
        let data = match options.format {
            ImageFormat::Png => encode_png(&pixels, width as u32, height as u32),
            ImageFormat::Jpeg => video.encode_rgbx_jpeg(&pixels, width as u32, height as u32, options.quality as u8),
        };
        Ok(Screenshot { data, format: options.format, width, height, screen_width, screen_height, region, seq })
    })
    .await
    .expect("screenshot panicked")
}

/// The pixels of a region of an RGB565 screen.
pub fn copy_region_565(screen: &[u16], screen_width: usize, r: AgentRect) -> Vec<u16> {
    let mut out = Vec::with_capacity((r.width * r.height) as usize);
    for y in 0..r.height as usize {
        let start = (r.y as usize + y) * screen_width + r.x as usize;
        out.extend_from_slice(&screen[start..start + r.width as usize]);
    }
    out
}

/// RGB565 (little-endian) to RGBX; `out` holds 4 bytes per pixel.
pub fn rgb565_to_rgbx(pixels: &[u16], out: &mut [u8]) {
    for (&p, o) in pixels.iter().zip(out.as_chunks_mut::<4>().0) {
        let v = ((p as u32) << 19 | ((p as u32) << 5) & (0b1111_1100 << 8) | (p as u32) >> 8) & 0b1111_1000_1111_1100_1111_1000;
        o.copy_from_slice(&v.to_le_bytes());
    }
}

const WEIGHT_BITS: u32 = 12;
const WEIGHT_ONE: i64 = 1 << WEIGHT_BITS;

/// Area-average downscale to RGBX; each source pixel is split between at most two output
/// pixels per axis, with weights that add up to exactly `WEIGHT_ONE`. `row_source(y, line)`
/// writes source row `y` into an RGBX line, so the whole source never needs to exist as RGBX.
pub fn downscale_rows(source_width: usize, source_height: usize, width: usize, height: usize, row_source: impl Fn(usize, &mut [u8])) -> Vec<u8> {
    let (x_index, x_first, x_second) = build_weights(source_width, width);
    let (y_index, y_first, y_second) = build_weights(source_height, height);
    let mut output = vec![0u8; width * height * 4];

    let mut row = vec![0u32; (width + 1) * 3];
    let mut current = vec![0u32; (width + 1) * 3];
    let mut next = vec![0u32; (width + 1) * 3];
    let mut output_row = 0;
    let mut line = vec![0u8; source_width * 4];
    for y in 0..source_height {
        row.fill(0);
        row_source(y, &mut line);
        for x in 0..source_width {
            let o = x_index[x] * 3;
            let first = x_first[x] as u32;
            let second = x_second[x] as u32;
            let (r, g, b) = (line[x * 4] as u32, line[x * 4 + 1] as u32, line[x * 4 + 2] as u32);
            row[o] += r * first;
            row[o + 1] += g * first;
            row[o + 2] += b * first;
            if second != 0 {
                row[o + 3] += r * second;
                row[o + 4] += g * second;
                row[o + 5] += b * second;
            }
        }

        if y_index[y] != output_row {
            emit(&current, &mut output, output_row, width);
            std::mem::swap(&mut current, &mut next);
            next.fill(0);
            output_row += 1;
        }

        let y_weight = y_first[y] as u32;
        let y_next_weight = y_second[y] as u32;
        for i in 0..width * 3 {
            current[i] = current[i].wrapping_add(row[i].wrapping_mul(y_weight));
        }
        if y_next_weight != 0 {
            for i in 0..width * 3 {
                next[i] = next[i].wrapping_add(row[i].wrapping_mul(y_next_weight));
            }
        }
    }

    emit(&current, &mut output, output_row, width);
    output
}

fn emit(sums: &[u32], output: &mut [u8], output_row: usize, width: usize) {
    let line = &mut output[output_row * width * 4..(output_row + 1) * width * 4];
    const HALF: u32 = 1 << (WEIGHT_BITS * 2 - 1);
    for x in 0..width {
        for c in 0..3 {
            line[x * 4 + c] = (sums[x * 3 + c].wrapping_add(HALF) >> (WEIGHT_BITS * 2)).min(255) as u8;
        }
        line[x * 4 + 3] = 255;
    }
}

fn build_weights(source_length: usize, length: usize) -> (Vec<usize>, Vec<u16>, Vec<u16>) {
    let cumulative = |edge: usize| -> i64 { (edge as i64 * length as i64 * WEIGHT_ONE + (source_length as i64 / 2)) / source_length as i64 };
    let mut index = vec![0; source_length];
    let mut first = vec![0u16; source_length];
    let mut second = vec![0u16; source_length];
    for s in 0..source_length {
        let o = (s as i64 * length as i64 / source_length as i64) as usize;
        let begin = cumulative(s);
        let end = cumulative(s + 1);
        let boundary = (o as i64 + 1) * WEIGHT_ONE;
        index[s] = o;
        if end > boundary && o + 1 < length {
            first[s] = (boundary - begin) as u16;
            second[s] = (end - boundary) as u16;
        } else {
            first[s] = (end - begin) as u16;
        }
    }
    (index, first, second)
}

/// 8-bit RGB PNG with the "Sub" filter on every row, zlib at the fastest level.
pub fn encode_png(pixels: &[u8], width: u32, height: u32) -> Vec<u8> {
    let mut zlib = flate2::write::ZlibEncoder::new(Vec::with_capacity(4096.max((width * height / 4) as usize)), flate2::Compression::fast());
    let mut line = vec![0u8; 1 + width as usize * 3];
    line[0] = 1;
    for y in 0..height as usize {
        let source = &pixels[y * width as usize * 4..(y + 1) * width as usize * 4];
        let (mut r, mut g, mut b) = (0u8, 0u8, 0u8);
        for x in 0..width as usize {
            let (nr, ng, nb) = (source[x * 4], source[x * 4 + 1], source[x * 4 + 2]);
            line[1 + x * 3] = nr.wrapping_sub(r);
            line[2 + x * 3] = ng.wrapping_sub(g);
            line[3 + x * 3] = nb.wrapping_sub(b);
            (r, g, b) = (nr, ng, nb);
        }
        zlib.write_all(&line).expect("in-memory zlib");
    }
    let idat = zlib.finish().expect("in-memory zlib");

    let mut header = [0u8; 13];
    header[..4].copy_from_slice(&width.to_be_bytes());
    header[4..8].copy_from_slice(&height.to_be_bytes());
    header[8] = 8; // bit depth
    header[9] = 2; // RGB

    let mut png = Vec::with_capacity(8 + 25 + 12 + idat.len() + 12);
    png.extend_from_slice(&[0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A]);
    write_chunk(&mut png, b"IHDR", &header);
    write_chunk(&mut png, b"IDAT", &idat);
    write_chunk(&mut png, b"IEND", &[]);
    png
}

fn write_chunk(out: &mut Vec<u8>, kind: &[u8; 4], data: &[u8]) {
    out.extend_from_slice(&(data.len() as u32).to_be_bytes());
    let start = out.len();
    out.extend_from_slice(kind);
    out.extend_from_slice(data);
    let crc = crc32(&out[start..]);
    out.extend_from_slice(&crc.to_be_bytes());
}

fn crc32(data: &[u8]) -> u32 {
    let mut crc = 0xFFFF_FFFFu32;
    for &b in data {
        crc ^= b as u32;
        for _ in 0..8 {
            crc = if crc & 1 != 0 { 0xEDB8_8320 ^ (crc >> 1) } else { crc >> 1 };
        }
    }
    !crc
}

/// Waits until the screen changed after `since` and then stayed unchanged for `settle_ms`;
/// gives up at `timeout_ms`. Without `require_change`, a screen that has not started to
/// change `change_timeout_ms` after the call (and `settle_ms`, whichever is longer) counts
/// as settled unchanged: the host takes a few hundred milliseconds to paint the effect of
/// an input. Returns `(seq, changed, timed_out)`.
pub async fn wait_for_settle(
    screen: &dyn Screen,
    since: u32,
    region: Option<AgentRect>,
    settle_ms: i32,
    timeout_ms: i32,
    require_change: bool,
    change_timeout_ms: i32,
) -> (u32, bool, bool) {
    let rect = region.map(|r| Rect { x: r.x as u32, y: r.y as u32, width: r.width as u32, height: r.height as u32 });
    let start = Instant::now();
    let settle = Duration::from_millis(settle_ms.max(0) as u64);
    let unchanged_after = Duration::from_millis(change_timeout_ms.max(settle_ms).max(0) as u64);
    let deadline = start + Duration::from_millis(timeout_ms.max(0) as u64);
    loop {
        // Take the waiter before the change check so an update in between is not missed;
        // taking it also asks the publisher for the next change.
        let waiter = screen.wait_for_update();
        let change = screen.change_since(since, rect);
        let now = Instant::now();
        let mut wait_until = deadline;
        if change.changed || !require_change {
            let settled_at = if !change.changed {
                start + unchanged_after
            } else if require_change {
                change.last_change + settle
            } else {
                change.last_change.max(start) + settle
            };
            if now >= settled_at {
                return (change.seq, change.changed, false);
            }
            wait_until = settled_at.min(deadline);
        }

        if now >= deadline {
            return (change.seq, change.changed, true);
        }

        let delay = wait_until.saturating_duration_since(now) + Duration::from_millis(1);
        let _ = tokio::time::timeout(delay, waiter).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rgbx_conversion() {
        let raw = copy_region_565(&[0, 0xF800, 0x07E0, 0x001F, 0, 0, 0, 0], 4, AgentRect { x: 1, y: 0, width: 3, height: 1 });
        assert_eq!(raw, vec![0xF800, 0x07E0, 0x001F]);
        let mut px = vec![0u8; 12];
        rgb565_to_rgbx(&raw, &mut px);
        assert_eq!(px, vec![248, 0, 0, 0, 0, 252, 0, 0, 0, 0, 248, 0]);
    }

    #[test]
    fn downscale_averages() {
        // 4x2 -> 2x1: each output pixel averages a 2x2 block.
        let mut src = vec![0u8; 4 * 2 * 4];
        for (i, v) in [0u8, 100, 200, 255, 50, 150, 250, 5].iter().enumerate() {
            src[i * 4] = *v;
            src[i * 4 + 1] = *v;
            src[i * 4 + 2] = *v;
        }
        let downscale = |src: &[u8], sw: usize, sh: usize, w: usize, h: usize| {
            downscale_rows(sw, sh, w, h, |y, line| line.copy_from_slice(&src[y * sw * 4..(y + 1) * sw * 4]))
        };
        let out = downscale(&src, 4, 2, 2, 1);
        assert_eq!(out, vec![75, 75, 75, 255, 178, 178, 178, 255]);

        // 3 -> 2 splits the middle pixel.
        let src: Vec<u8> = [0u8, 90, 180].iter().flat_map(|v| [*v, *v, *v, 0]).collect();
        let out = downscale(&src, 3, 1, 2, 1);
        assert_eq!(out, vec![30, 30, 30, 255, 150, 150, 150, 255]);
    }

    #[test]
    fn png_is_valid() {
        let png = encode_png(&[255, 0, 0, 0, 0, 255, 0, 0], 2, 1);
        assert_eq!(&png[..8], &[0x89, b'P', b'N', b'G', 13, 10, 26, 10]);
        assert_eq!(&png[12..16], b"IHDR");
        assert_eq!(crc32(b"IEND"), 0xAE42_6082);
        assert!(png.ends_with(&[0, 0, 0, 0, b'I', b'E', b'N', b'D', 0xAE, 0x42, 0x60, 0x82]));
    }
}
