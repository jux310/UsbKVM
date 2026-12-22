//! Pi checks for the video crate. Run with `nice -n 19` and from /tmp copies.
//!
//!   video_bench jpeg [FRAME.raw WIDTH HEIGHT]   libjpeg-turbo timings (q80 4:2:0)
//!   video_bench jpeg-seq WIDTH HEIGHT FRAME.raw...
//!                                               the rect stream's encode of the changes
//!                                               between consecutive frames
//!   video_bench hw [FRAME.raw WIDTH HEIGHT] [OUTDIR]
//!                                               V4L2 H.264
//!   video_bench bars [OUTDIR]                   V4L2 H.264 of flat colour bars, to tell
//!                                               which YCbCr matrix the firmware uses
//!   video_bench publisher [SECONDS]            publisher + rect hub (+ H.264) on a
//!                                               synthetic scrolling source
//!
//! FRAME.raw is RGB565 little-endian; its line stride is the file size divided by the
//! height. Without it a desktop-like test pattern is used (1280x1024 and 1600x900).

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use video::jpeg::{Decompressor, Subsampling};
use video::synthetic::SyntheticSource;
use video::v4l2::{DEFAULT_DEVICE, V4l2Encoder, V4l2Options};
use video::wire::{h264_nal_types, parse_rects};
use video::yuv::{self, PlaneSizes};
use video::*;

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.first().map(String::as_str) {
        Some("jpeg") => jpeg(&args[1..]),
        Some("jpeg-seq") => jpeg_seq(&args[1..]),
        Some("hw") => hw(&args[1..]),
        Some("bars") => bars(args.get(1).map_or("/tmp", String::as_str)),
        Some("publisher") => publisher(args.get(1).and_then(|s| s.parse().ok()).unwrap_or(5)),
        _ => {
            eprintln!("usage: video_bench jpeg|jpeg-seq|hw|bars|publisher ...");
            std::process::exit(2);
        }
    }
    println!("VmHWM {}", vm_hwm());
}

fn vm_hwm() -> String {
    std::fs::read_to_string("/proc/self/status")
        .ok()
        .and_then(|s| s.lines().find(|l| l.starts_with("VmHWM:")).map(|l| l[6..].trim().to_string()))
        .unwrap_or_default()
}

/// RGB565 frame, packed (stride = width).
struct Frame {
    width: usize,
    height: usize,
    pixels: Vec<u16>,
    label: String,
}

fn load_frames(args: &[String]) -> Vec<Frame> {
    if args.len() >= 3 {
        let (path, width, height): (&str, usize, usize) = (&args[0], args[1].parse().unwrap(), args[2].parse().unwrap());
        let raw = std::fs::read(path).expect("read frame");
        assert!(raw.len() % height == 0 && raw.len() / height >= width * 2, "{path}: not {height} rows of {width} pixels");
        let stride = raw.len() / height / 2;
        let all: Vec<u16> = raw.as_chunks::<2>().0.iter().map(|b| u16::from_le_bytes(*b)).collect();
        let mut pixels = Vec::with_capacity(width * height);
        for y in 0..height {
            pixels.extend_from_slice(&all[y * stride..y * stride + width]);
        }
        vec![Frame { width, height, pixels, label: format!("{path} {width}x{height}") }]
    } else {
        [(1280, 1024), (1600, 900)].iter().map(|&(w, h)| Frame { width: w, height: h, pixels: pattern(w, h), label: format!("pattern {w}x{h}") }).collect()
    }
}

fn rgb565(r: usize, g: usize, b: usize) -> u16 {
    (((r & 0xf8) << 8) | ((g & 0xfc) << 3) | ((b & 0xff) >> 3)) as u16
}

/// A desktop-like frame: title bar, dense pseudo text, colour
/// bars and a gradient.
fn pattern(width: usize, height: usize) -> Vec<u16> {
    let mut px = vec![0u16; width * height];
    let bg = rgb565(0x1e, 0x1e, 0x1e);
    let ink = [rgb565(0xd4, 0xd4, 0xd4), rgb565(0x56, 0x9c, 0xd6), rgb565(0xb5, 0xce, 0xa8), rgb565(0xce, 0x91, 0x78)];
    for y in 0..height {
        for x in 0..width {
            px[y * width + x] = if y < 32 {
                rgb565(0x2d, 0x5f, 0xb3)
            } else if y >= height - 40 {
                rgb565(x * 255 / width, 0x40, 255 - x * 255 / width)
            } else if x >= width - 160 {
                rgb565(((x / 20) & 1) * 255, ((x / 40) & 1) * 255, ((x / 80) & 1) * 255)
            } else {
                bg
            };
        }
    }
    let next = |mut x: u32| {
        x ^= x << 13;
        x ^= x >> 17;
        x ^= x << 5;
        x
    };
    let mut seed = 12345u32;
    let mut ly = 40;
    while ly + 12 < height - 48 {
        let mut lx = 4;
        while lx + 8 < width - 168 {
            seed = next(seed);
            if seed >> 29 != 0 {
                let fg = ink[((seed >> 8) & 3) as usize];
                let mut glyph = seed;
                for gy in 0..12 {
                    glyph = next(glyph);
                    for gx in 0..8 {
                        if glyph & (1 << (gx + 8)) != 0 {
                            px[(ly + gy) * width + lx + gx] = fg;
                        }
                    }
                }
            }
            lx += 10;
        }
        ly += 14;
    }
    px
}

fn time<T>(iterations: usize, mut f: impl FnMut() -> T) -> (f64, T) {
    let mut last = f(); // warm up
    let start = Instant::now();
    for _ in 0..iterations {
        last = f();
    }
    (start.elapsed().as_secs_f64() * 1000.0 / iterations as f64, last)
}

fn psnr(pixels: &[u16], width: usize, height: usize, jpeg: &[u8]) -> f64 {
    let mut d = Decompressor::new().unwrap();
    let mut rgbx = vec![0u8; width * height * 4];
    d.decompress_rgbx(jpeg, &mut rgbx, width, width * 4, height).unwrap();
    let mut sum = 0.0;
    for (p, q) in pixels.iter().zip(rgbx.as_chunks::<4>().0) {
        let e = yuv::rgb565_to_rgbx(*p);
        for k in 0..3 {
            let diff = e[k] as f64 - q[k] as f64;
            sum += diff * diff;
        }
    }
    10.0 * (255.0f64 * 255.0 / (sum / (width * height * 3) as f64).max(1e-9)).log10()
}

/// The rects of a typical update: a scrolled window body plus small changes
/// (cursor, caret, clock, title, a toolbar button), as DirtyTiles would cover them.
fn typical_rects(width: usize, height: usize) -> Vec<Rect> {
    let mut tiles = DirtyTiles::with_size(width, height);
    let mark = |t: &mut DirtyTiles, x: usize, y: usize, w: usize, h: usize| {
        for row in (y >> 5)..=((y + h - 1) >> 5) {
            let c0 = x >> t.tile_width_shift();
            let c1 = (x + w - 1) >> t.tile_width_shift();
            t.mark_row(row, (c0..=c1).fold(0u64, |m, c| m | (1 << c)));
        }
    };
    mark(&mut tiles, 200, 160, width / 2, height / 2); // window body
    mark(&mut tiles, width - 120, height - 30, 100, 20); // clock
    mark(&mut tiles, 40, 40, 300, 20); // title
    mark(&mut tiles, width - 400, 80, 24, 24); // toolbar button
    mark(&mut tiles, 70, height - 200, 12, 20); // caret
    mark(&mut tiles, width - 60, 400, 20, 30); // cursor
    let mut rects = Vec::new();
    tiles.to_rects(&mut rects);
    rects
}

fn jpeg(args: &[String]) {
    let iterations: usize = std::env::var("ITER").ok().and_then(|s| s.parse().ok()).unwrap_or(20);
    for frame in load_frames(args) {
        let (w, h) = (frame.width, frame.height);
        println!("== {} ({iterations} iterations)", frame.label);
        let sizes = PlaneSizes::new(w, h, Subsampling::S420);
        let mut planes = vec![0u8; sizes.luma_len() + 2 * sizes.chroma_len()];
        let (ms, _) = time(iterations, || {
            let (y, rest) = planes.split_at_mut(sizes.luma_len());
            let (cb, cr) = rest.split_at_mut(sizes.chroma_len());
            yuv::convert(&frame.pixels, w, h, w, Subsampling::S420, y, sizes.luma_width, cb, cr, sizes.chroma_width);
        });
        println!("RGB565 to YCbCr 4:2:0: {ms:.2} ms");

        for input in [JpegInput::Yuv, JpegInput::Rgbx] {
            let settings = EncoderSettings { quality: 80, subsampling: Subsampling::S420, input };
            let mut encoder = JpegFrameEncoder::new(settings).unwrap();
            let mut out = Vec::new();
            let (ms, _) = time(iterations, || {
                out.clear();
                encoder.encode(&frame.pixels, w, h, w, &mut out).unwrap()
            });
            println!("full-screen encode from {input:?}: {ms:.2} ms, {:.1} kB, PSNR {:.1} dB", out.len() as f64 / 1e3, psnr(&frame.pixels, w, h, &out));
        }

        // A typical update, encoded as the rect hub does it: copy out, one JPEG per rect.
        let rects = typical_rects(w, h);
        let area: usize = rects.iter().map(Rect::area).sum();
        let mut encoder = JpegFrameEncoder::new(EncoderSettings::default()).unwrap();
        let mut staging = vec![0u16; area];
        let mut out = Vec::new();
        let (ms, _) = time(iterations, || {
            let mut offset = 0;
            for r in &rects {
                for row in 0..r.height {
                    let s = (r.y + row) * w + r.x;
                    staging[offset + row * r.width..offset + (row + 1) * r.width].copy_from_slice(&frame.pixels[s..s + r.width]);
                }
                offset += r.area();
            }
            out.clear();
            let mut offset = 0;
            for r in &rects {
                out.extend_from_slice(&[0; 12]);
                encoder.encode(&staging[offset..offset + r.area()], r.width, r.height, r.width, &mut out).unwrap();
                offset += r.area();
            }
        });
        println!("{} rects ({:.0}% of the screen): {ms:.2} ms per update, {:.1} kB", rects.len(), area as f64 * 100.0 / (w * h) as f64, out.len() as f64 / 1e3);
    }
}

/// Encodes the changes between consecutive frames the way the rect hub does: tiles from
/// a full compare, rects, copy out, one JPEG per rect (q80 4:2:0 from YUV).
fn jpeg_seq(args: &[String]) {
    let (w, h): (usize, usize) = (args[0].parse().unwrap(), args[1].parse().unwrap());
    let frames: Vec<Vec<u16>> = args[2..]
        .iter()
        .map(|path| {
            let raw = std::fs::read(path).expect("read frame");
            let stride = raw.len() / h / 2;
            let all: Vec<u16> = raw.as_chunks::<2>().0.iter().map(|b| u16::from_le_bytes(*b)).collect();
            (0..h).flat_map(|y| all[y * stride..y * stride + w].to_vec()).collect()
        })
        .collect();
    for step in [1, 2] {
        let mut encoder = JpegFrameEncoder::new(EncoderSettings::default()).unwrap();
        let (mut total_ms, mut total_rects, mut total_bytes, mut updates, mut area) = (0.0, 0, 0, 0, 0);
        let mut screen = frames[0].clone();
        let mut i = step;
        while i < frames.len() {
            let mut tiles = DirtyTiles::with_size(w, h);
            video::publisher::copy_changed(&frames[i], w, &mut screen, w, h, &mut tiles);
            let mut rects = Vec::new();
            tiles.to_rects(&mut rects);
            let start = Instant::now();
            let mut out = Vec::new();
            for r in &rects {
                let mut staging = vec![0u16; r.area()];
                for row in 0..r.height {
                    let s = (r.y + row) * w + r.x;
                    staging[row * r.width..(row + 1) * r.width].copy_from_slice(&screen[s..s + r.width]);
                }
                out.extend_from_slice(&[0; 12]);
                encoder.encode(&staging, r.width, r.height, r.width, &mut out).unwrap();
            }
            total_ms += start.elapsed().as_secs_f64() * 1000.0;
            total_rects += rects.len();
            total_bytes += out.len();
            area += rects.iter().map(Rect::area).sum::<usize>();
            updates += 1;
            i += step;
        }
        let n = updates.max(1) as f64;
        println!(
            "every {step} frame(s): {updates} updates, {:.2} ms each, {:.2} rects, {:.1} kB, {:.0}% of the screen",
            total_ms / n,
            total_rects as f64 / n,
            total_bytes as f64 / 1e3 / n,
            area as f64 * 100.0 / n / (w * h) as f64
        );
    }
}

fn report(codec: &str, ms: &[f64], sizes: &[usize]) {
    let mut warm: Vec<f64> = ms[1..].to_vec();
    warm.sort_by(f64::total_cmp);
    let p95 = warm[((0.95 * warm.len() as f64).ceil() as usize).clamp(1, warm.len()) - 1];
    let mut s: Vec<usize> = sizes[1..].to_vec();
    s.sort();
    println!(
        "{codec}: cold {:.1} ms, median {:.1} ms, p95 {p95:.1} ms, max {:.1} ms; bytes median {}, first frames {:?}",
        ms[0],
        warm[warm.len() / 2],
        warm[warm.len() - 1],
        s[s.len() / 2],
        &sizes[..sizes.len().min(10)]
    );
}

fn hw(args: &[String]) {
    let frames: usize = std::env::var("FRAMES").ok().and_then(|s| s.parse().ok()).unwrap_or(30);
    let out_dir = args.get(3).cloned().or_else(|| (args.len() == 1).then(|| args[0].clone())).unwrap_or_else(|| "/tmp".into());
    let frame = load_frames(if args.len() >= 3 { &args[..3] } else { &[] }).remove(0);
    let (w, h) = (frame.width, frame.height);
    println!("{}: {frames} frames, output in {out_dir}", frame.label);
    println!("Probe {DEFAULT_DEVICE}: H.264 {}", V4l2Encoder::is_available(DEFAULT_DEVICE));
    let mut ok = true;

    // H.264 on a scrolling view, one forced IDR halfway.
    const SCROLL_ROWS: usize = 64;
    let mut tall = frame.pixels.clone();
    tall.extend_from_slice(&frame.pixels[..w * SCROLL_ROWS]);
    let options = V4l2Options { width: w, height: h, bitrate: 6_000_000, fps: 30, idr_period: 0, ..V4l2Options::default() };
    match V4l2Encoder::open(&options) {
        Err(e) => {
            println!("H.264: {e}");
            ok = false;
        }
        Ok(mut encoder) => {
            let mut stream = Vec::new();
            let mut ms = Vec::new();
            let mut sizes = Vec::new();
            let mut key_frames = Vec::new();
            for i in 0..frames {
                let offset = (i * 4 % SCROLL_ROWS) * w;
                let view = video::as_le_bytes(&tall[offset..offset + w * h]);
                let t0 = Instant::now();
                let (au, key) = encoder.encode(view, w, h, w * 2, i == frames / 2).unwrap();
                ms.push(t0.elapsed().as_secs_f64() * 1000.0);
                sizes.push(au.len());
                if key {
                    key_frames.push(i);
                }
                stream.push(H264Packet::new(au, key, None, i as u64 + 1));
            }
            report("H.264", &ms, &sizes);
            let mut annexb = Vec::new();
            for (i, p) in stream.iter().enumerate() {
                let nals = h264_nal_types(p.access_unit());
                let has_idr = nals.contains(&5);
                let slices = nals.iter().filter(|&&t| (1..=5).contains(&t)).count();
                let sps_pps = nals.contains(&7) && nals.contains(&8);
                if p.key_frame() != has_idr || slices == 0 || (has_idr && !sps_pps) {
                    println!("H.264 frame {i}: key flag {} NAL types {nals:?}: INVALID", p.key_frame());
                    ok = false;
                }
                if i == 0 || i == frames / 2 || i == 1 {
                    println!("H.264 frame {i}: key {} NAL types {nals:?}", p.key_frame());
                }
                annexb.extend_from_slice(p.access_unit());
            }
            ok &= key_frames.first() == Some(&0) && key_frames.contains(&(frames / 2));
            let path = format!("{out_dir}/rs-frame.h264");
            std::fs::write(&path, &annexb).unwrap();
            println!("H.264 keyframes at {key_frames:?} (forced at {}), stream written to {path}", frames / 2);
        }
    }
    println!("hw checks: {}", if ok { "OK" } else { "FAILED" });
}

/// Five flat bars (red, green, blue, the Windows accent blue, grey) from the hardware
/// encoder, with the YCbCr values each matrix would give them. `ffmpeg` prints the ones in
/// the stream, without converting them.
fn bars(out_dir: &str) {
    const BAR: usize = 256;
    let colors = [(255, 0, 0), (0, 255, 0), (0, 0, 255), (0x00, 0x78, 0xd4), (128, 128, 128)].map(|(r, g, b)| rgb565(r, g, b));
    let (w, h) = (BAR * colors.len(), 720);
    let pixels: Vec<u16> = (0..w * h).map(|i| colors[i % w / BAR]).collect();
    let options = V4l2Options { bitrate: 6_000_000, fps: 30, idr_period: 0, ..V4l2Options::default() };
    let mut encoder = match V4l2Encoder::open(&options) {
        Ok(encoder) => encoder,
        Err(e) => return println!("H.264: {e}"),
    };
    let (au, _) = encoder.encode(video::as_le_bytes(&pixels), w, h, w * 2, false).unwrap();
    let path = format!("{out_dir}/bars.h264");
    std::fs::write(&path, au).unwrap();
    println!("{path}: {w}x{h}, one IDR. Limited range YCbCr of red, green, blue, 0078d4 and grey, all Y, then Cb, then Cr:");
    for (name, kr, kb) in [("BT.601", 0.299, 0.114), ("BT.709", 0.2126, 0.0722)] {
        let planes = colors.map(|color| ycbcr(color, kr, kb));
        println!("{name}: {:?}", [0, 1, 2].map(|plane| planes.map(|p| p[plane])));
    }
    println!("in the stream: ffmpeg -v error -i {path} -vf scale=5:1:flags=neighbor,format=yuv444p -f rawvideo - | od -An -tu1");
}

/// Limited range YCbCr of an RGB565 pixel, its channels expanded by bit replication as the
/// firmware does.
fn ycbcr(pixel: u16, kr: f64, kb: f64) -> [u8; 3] {
    let (r, g, b) = (pixel >> 11, pixel >> 5 & 0x3f, pixel & 0x1f);
    let [r, g, b] = [r << 3 | r >> 2, g << 2 | g >> 4, b << 3 | b >> 2].map(|v| v as f64 / 255.0);
    let y = kr * r + (1.0 - kr - kb) * g + kb * b;
    [16.0 + 219.0 * y, 128.0 + 112.0 * (b - y) / (1.0 - kb), 128.0 + 112.0 * (r - y) / (1.0 - kr)].map(|v| v.round() as u8)
}

/// A synthetic host: scrolls an 800x600 window of a 1280x1024 desktop, each frame in
/// two transfers (the second ends with a frame sync), with a viewer on the rect stream
/// and, when the hardware is free, one on the H.264 stream.
fn publisher(seconds: u64) {
    let (w, h) = (1280, 1024);
    let base = pattern(w, h);
    let mut synth = SyntheticSource::new(w, h, w, 0);
    synth.memory[..w * h].copy_from_slice(&base);
    let source = Arc::new(Mutex::new(synth));
    let store = FrameStore::new(1920 * 1080, w, h);
    let publisher = Arc::new(Publisher::new(
        source.clone(),
        store.clone(),
        PublisherOptions { check_partial_diffs: std::env::var("CHECK").is_ok(), ..PublisherOptions::default() },
    ));
    let rects = RectStreamHub::new(store.clone());
    let h264 = H264Hub::new(store.clone(), H264Options::default());
    let use_h264 = h264.is_available() && std::env::var("NO_H264").is_err();
    let stop = Arc::new(AtomicBool::new(false));

    let decoder = {
        let (source, publisher, stop) = (source.clone(), publisher.clone(), stop.clone());
        std::thread::spawn(move || {
            let (x0, y0, ww, wh) = (200, 160, 800, 600); // the scrolled window
            let mut k = 0usize;
            let start = Instant::now();
            while !stop.load(Ordering::Acquire) {
                k += 1;
                for half in 0..2 {
                    {
                        let mut s = source.lock().unwrap();
                        let rows = wh / 2;
                        for row in half * rows..(half + 1) * rows {
                            let from = (y0 + (row + k * 4) % wh) * w + x0;
                            let line: Vec<u16> = base[from..from + ww].to_vec();
                            let at = (y0 + row) * w + x0;
                            s.memory[at..at + ww].copy_from_slice(&line);
                            s.mark_written(((y0 + row) * w + x0) * 2, ww * 2);
                        }
                        if half == 1 {
                            publisher.on_frame_sync(&mut *s);
                        }
                    }
                    publisher.on_transfer_processed(half == 1, false);
                    // A frame's transfers come back to back, then the host pauses.
                    std::thread::sleep(Duration::from_millis(if half == 0 { 2 } else { 12 }));
                }
            }
            (k, start.elapsed())
        })
    };

    let viewer = {
        let (rects, stop) = (rects.clone(), stop.clone());
        std::thread::spawn(move || {
            let sub = rects.subscribe(EncoderSettings::default()).unwrap();
            let (mut packets, mut bytes, mut rect_count, mut latency, mut samples) = (0, 0, 0, 0.0, 0);
            let mut decoder = Decompressor::new().unwrap();
            while !stop.load(Ordering::Acquire) {
                let Some(Some(p)) = sub.next_blocking(Some(Duration::from_millis(200))) else { continue };
                if let Some(t) = p.source_timestamp() {
                    latency += t.elapsed().as_secs_f64() * 1000.0;
                    samples += 1;
                }
                let records = parse_rects(p.bytes()).expect("rect stream parses");
                for r in &records {
                    let info = decoder.header(r.image).expect("valid JPEG");
                    assert!(r.x as usize + info.width <= w && r.y as usize + info.height <= h);
                }
                packets += 1;
                rect_count += records.len();
                bytes += p.len();
            }
            (packets, rect_count, bytes, latency / samples.max(1) as f64)
        })
    };

    let h264_viewer = use_h264.then(|| {
        let (h264, stop) = (h264.clone(), stop.clone());
        std::thread::spawn(move || {
            let sub = h264.subscribe();
            let (mut frames, mut keys, mut bytes, mut latency, mut samples, mut last_seq, mut ok) = (0, 0, 0, 0.0, 0, 0, true);
            while !stop.load(Ordering::Acquire) {
                let Some(Some(p)) = sub.next_blocking(Some(Duration::from_millis(200))) else { continue };
                if let Some(t) = p.source_timestamp() {
                    latency += t.elapsed().as_secs_f64() * 1000.0;
                    samples += 1;
                }
                let nals = h264_nal_types(p.access_unit());
                ok &= (frames > 0 || p.key_frame()) && p.key_frame() == nals.contains(&5);
                ok &= p.sequence() == last_seq + 1 || p.key_frame();
                last_seq = p.sequence();
                frames += 1;
                keys += p.key_frame() as usize;
                bytes += p.len();
            }
            (frames, keys, bytes, latency / samples.max(1) as f64, ok)
        })
    });

    std::thread::sleep(Duration::from_secs(seconds));
    stop.store(true, Ordering::Release);
    let (host_frames, elapsed) = decoder.join().unwrap();
    let (packets, rect_count, bytes, latency) = viewer.join().unwrap();
    let stats = video::stats::totals();
    println!(
        "host: {host_frames} frames in {:.1} s ({:.1} fps, two transfers each, sync on the second)",
        elapsed.as_secs_f64(),
        host_frames as f64 / elapsed.as_secs_f64()
    );
    println!(
        "rects viewer: {packets} packets ({:.1} fps), {:.1} rects per packet, {:.0} kB/s, latency decoded to received {latency:.1} ms; encode {:.1} ms per packet",
        packets as f64 / elapsed.as_secs_f64(),
        rect_count as f64 / packets.max(1) as f64,
        bytes as f64 / 1e3 / elapsed.as_secs_f64(),
        stats.video_encode_ns as f64 / 1e6 / stats.video_frames_encoded.max(1) as f64
    );
    if let Some(v) = h264_viewer {
        let (frames, keys, bytes, latency, ok) = v.join().unwrap();
        println!(
            "H.264 viewer: {frames} frames ({:.1} fps), {keys} keyframes, {:.0} kB/s, latency decoded to received {latency:.1} ms, encode {:.1} ms, stream checks {}",
            frames as f64 / elapsed.as_secs_f64(),
            bytes as f64 / 1e3 / elapsed.as_secs_f64(),
            stats.h264_encode_ns as f64 / 1e6 / stats.h264_frames.max(1) as f64,
            if ok { "OK" } else { "FAILED" }
        );
    } else {
        println!("H.264 viewer: skipped (encoder busy or missing)");
    }
    println!(
        "publisher: {} diffs ({} full), copy {:.2} ms, wait {:.2} ms per diff; {} at a sync, {} sync timeouts, decoder stalled {:.0} ms in total",
        stats.frames_copied,
        stats.full_diffs,
        stats.frame_copy_ns as f64 / 1e6 / stats.frames_copied.max(1) as f64,
        stats.publish_wait_ns as f64 / 1e6 / stats.frames_copied.max(1) as f64,
        stats.sync_publishes,
        stats.sync_timeouts,
        stats.decoder_stall_ns as f64 / 1e6
    );

    // Everything the host drew reaches the store.
    assert!(publisher.flush().wait_timeout(Duration::from_secs(1)));
    let same = {
        let frame = store.lock();
        let s = source.lock().unwrap();
        frame.pixels() == &s.memory[..w * h]
    };
    let (checked, missed) = publisher.partial_diff_checks();
    println!("final frame matches the source: {same}; partial diffs checked {checked}, missed {missed}");
}
