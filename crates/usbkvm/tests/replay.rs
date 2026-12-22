//! `--replay`: the whole daemon (startup order, gadget loops, the real decoder, publisher
//! and encoders, HTTP) from a recording.

mod common;

use std::time::Duration;

use common::*;

const WIDTH: u16 = 64;
const HEIGHT: u16 = 48;
const RED: u16 = 0xF800;
const BLUE: u16 = 0x001F;

fn reg(out: &mut Vec<u8>, address: u8, value: u8) {
    out.extend([0xaf, 0x20, address, value]);
}

/// Sets a mode; `stride_bytes` 0 means lines of twice the width.
fn mode(out: &mut Vec<u8>, width: u16, height: u16, stride_bytes: u32) {
    for (a, v) in [(0x0f, width >> 8), (0x10, width & 0xff), (0x17, height >> 8), (0x18, height & 0xff)] {
        reg(out, a, v as u8);
    }
    for a in 0x20..0x23 {
        reg(out, a, 0); // base 0
    }
    for (i, a) in (0x23..0x26).enumerate() {
        reg(out, a, (stride_bytes >> (16 - 8 * i)) as u8);
    }
}

/// Appends a transfer to a recording.
fn record(data: &mut Vec<u8>, ms: i64, transfer: &[u8]) {
    data.extend_from_slice(&(ms * 10_000).to_le_bytes());
    data.extend_from_slice(&(transfer.len() as i32).to_le_bytes());
    data.extend_from_slice(transfer);
}

/// The final frame: red top half, blue bottom half.
fn color(y: u16) -> u16 {
    if y < HEIGHT / 2 { RED } else { BLUE }
}

/// A DisplayLink stream: the first transfer sets a 64x48 mode (RGB565 plane at 0, lines
/// `padding` pixels longer than the mode), then each transfer fills one line between a
/// register lock and a frame sync.
fn write_recording(path: &std::path::Path, padding: u16) {
    let stride = WIDTH + padding;
    let mut data = Vec::new();
    for y in 0..HEIGHT {
        let mut t = Vec::new();
        reg(&mut t, 0xff, 0);
        if y == 0 {
            mode(&mut t, WIDTH, HEIGHT, if padding == 0 { 0 } else { stride as u32 * 2 });
        }
        // Fill16: target, total, then one run of `total` pixels.
        let target = y as u32 * stride as u32 * 2;
        t.extend([0xaf, 0x69, (target >> 16) as u8, (target >> 8) as u8, target as u8, WIDTH as u8, WIDTH as u8]);
        t.extend(color(y).to_be_bytes());
        reg(&mut t, 0xff, 1);
        record(&mut data, y as i64 * 5, &t);
    }
    std::fs::write(path, data).unwrap();
}

async fn get(addr: std::net::SocketAddr, path: &str, headers: &[(&str, &str)]) -> (http::StatusCode, http::HeaderMap, bytes::Bytes) {
    send(addr, http::Method::GET, path, headers, None).await
}

/// A 640x480 screen that never rests: three frames 20 ms apart, every line of another color, so
/// that each pass changes the whole screen and its JPEG is large.
fn write_busy_recording(path: &std::path::Path) {
    let (width, height) = (640u32, 480u32);
    let mut data = Vec::new();
    let mut color = 1u32;
    for frame in 0..3 {
        let mut t = Vec::new();
        reg(&mut t, 0xff, 0);
        mode(&mut t, width as u16, height as u16, 0);
        for y in 0..height {
            color = color.wrapping_mul(1664525).wrapping_add(1013904223);
            for x in (0..width).step_by(128) {
                let target = (y * width + x) * 2;
                t.extend([0xaf, 0x69, (target >> 16) as u8, (target >> 8) as u8, target as u8, 128, 128]);
                t.extend(((color >> 16) as u16).to_be_bytes());
            }
        }
        reg(&mut t, 0xff, 1);
        record(&mut data, frame * 20, &t);
    }
    std::fs::write(path, data).unwrap();
}

type Daemon = tokio::task::JoinHandle<anyhow::Result<()>>;

/// Runs the daemon on a recording until the returned sender fires.
fn start(recording: &std::path::Path, workers: &str) -> (std::net::SocketAddr, Daemon, tokio::sync::oneshot::Sender<()>) {
    let port = std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
    let listen = format!("127.0.0.1:{port}");
    let options = usbkvm::parse_options(&["-l", &listen, "--replay", recording.to_str().unwrap(), "--attach", "--decode-workers", workers]).unwrap();
    let (stop_tx, stop_rx) = tokio::sync::oneshot::channel::<()>();
    let daemon = tokio::spawn(usbkvm::run_until(options, None, async move {
        let _ = stop_rx.await;
    }));
    (listen.parse().unwrap(), daemon, stop_tx)
}

async fn stop(daemon: Daemon, stop: tokio::sync::oneshot::Sender<()>) {
    assert!(!daemon.is_finished());
    stop.send(()).unwrap();
    tokio::time::timeout(Duration::from_secs(5), daemon).await.expect("daemon stops").unwrap().unwrap();
}

async fn replay(workers: &str, padding: u16) {
    let dir = temp_dir(&format!("replay-{workers}-{padding}"));
    let recording = dir.join("rec.bin");
    write_recording(&recording, padding);
    let (addr, daemon, stop_daemon) = start(&recording, workers);
    let mut info = serde_json::Value::Null;
    for _ in 0..200 {
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(!daemon.is_finished(), "the daemon stopped");
        if tokio::net::TcpStream::connect(addr).await.is_err() {
            continue;
        }
        let (status, _, body) = get(addr, "/api/agent/v1/info", &[]).await;
        assert_eq!(status, http::StatusCode::OK);
        info = serde_json::from_slice(&body).unwrap();
        if info["screen"] == serde_json::json!({"width": WIDTH, "height": HEIGHT}) {
            break;
        }
    }
    assert_eq!(info["screen"], serde_json::json!({"width": WIDTH, "height": HEIGHT}), "the host's mode is published: {info}");
    assert_eq!(info["usb"]["state"], "configured");

    // The screenshot shows the decoded frame once a pass is complete (lossless enough at
    // quality 100, 4:4:4).
    let mut pixels = Vec::new();
    for _ in 0..100 {
        let (status, headers, jpeg) = get(addr, "/api/agent/v1/screenshot?format=jpeg&quality=100", &[]).await;
        assert_eq!(status, http::StatusCode::OK);
        assert_eq!(header(&headers, "content-type"), "image/jpeg");
        let mut d = video::jpeg::Decompressor::new().unwrap();
        let info = d.header(&jpeg).unwrap();
        assert_eq!((info.width, info.height), (WIDTH as usize, HEIGHT as usize));
        pixels = vec![0u8; WIDTH as usize * HEIGHT as usize * 4];
        d.decompress_rgbx(&jpeg, &mut pixels, WIDTH as usize, WIDTH as usize * 4, HEIGHT as usize).unwrap();
        let at = |x: usize, y: usize| &pixels[(y * WIDTH as usize + x) * 4..][..3];
        if at(10, 5)[0] > 200 && at(10, 5)[2] < 50 && at(10, 40)[2] > 200 && at(10, 40)[0] < 50 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let at = |x: usize, y: usize| pixels[(y * WIDTH as usize + x) * 4..][..3].to_vec();
    assert!(at(10, 5)[0] > 200 && at(10, 5)[2] < 50, "top half red: {:?}", at(10, 5));
    assert!(at(10, 40)[2] > 200 && at(10, 40)[0] < 50, "bottom half blue: {:?}", at(10, 40));

    // The rect stream starts with the whole screen.
    let mut response = send_streaming(addr, http::Method::GET, "/kvm/screen.mjpeg", &[("accept", "image/mjpeg+rects")], None).await;
    assert_eq!(response.status(), http::StatusCode::OK);
    let packet = read_at_least(response.body_mut(), 12).await;
    assert_eq!(&packet[..8], &[WIDTH as u8, 0, HEIGHT as u8, 0, 0, 0, 0, 0]);
    drop(response);

    // No VideoCore encoder here: 404 makes the viewer use the JPEG stream.
    let (status, _, _) = send(addr, http::Method::POST, "/kvm/screen.webrtc", &[("content-type", "application/json")], Some(br#"{"sdp":"v=0"}"#)).await;
    assert!(status == http::StatusCode::NOT_FOUND || status == http::StatusCode::BAD_REQUEST, "{status}");

    let (status, _, body) = get(addr, "/kvm/viewer.html", &[]).await;
    assert_eq!(status, http::StatusCode::OK);
    assert!(text(&body).contains("viewer.js"));
    stop(daemon, stop_daemon).await;
    std::fs::remove_dir_all(dir).unwrap();
}

async fn watch(addr: std::net::SocketAddr, quality: u32) -> http::Response<hyper::body::Incoming> {
    let path = format!("/kvm/screen.mjpeg?quality={quality}&subsampling=444");
    send_streaming(addr, http::Method::GET, &path, &[("accept", "image/mjpeg+rects")], None).await
}

/// Viewers that stop reading neither hold up another one nor keep their encoder once gone.
#[tokio::test(flavor = "multi_thread")]
async fn stalled_viewers_hold_up_nobody_and_free_their_encoder() {
    /// More than the sockets of a stalled viewer buffer.
    const ENOUGH: usize = 8 << 20;
    let dir = temp_dir("replay-stalled");
    let recording = dir.join("rec.bin");
    write_busy_recording(&recording);
    let (addr, daemon, stop_daemon) = start(&recording, "3");
    let deadline = std::time::Instant::now() + Duration::from_secs(30);
    while tokio::net::TcpStream::connect(addr).await.is_err() {
        assert!(std::time::Instant::now() < deadline && !daemon.is_finished(), "the daemon does not listen");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    // One stalled viewer shares the encoder of the one that reads, the other has its own.
    let mut stalled = Vec::new();
    for quality in [100, 90] {
        use tokio::io::AsyncWriteExt;
        let mut viewer = tokio::net::TcpStream::connect(addr).await.unwrap();
        let request = format!("GET /kvm/screen.mjpeg?quality={quality}&subsampling=444 HTTP/1.1\r\nHost: {addr}\r\nAccept: image/mjpeg+rects\r\n\r\n");
        viewer.write_all(request.as_bytes()).await.unwrap();
        stalled.push(viewer);
    }
    let mut reading = watch(addr, 100).await;
    assert_eq!(reading.status(), http::StatusCode::OK);
    let mut received = 0;
    while received < ENOUGH {
        let packets = read_at_least(reading.body_mut(), 1).await;
        assert!(!packets.is_empty(), "the stream ended after {received} bytes");
        received += packets.len();
    }

    // All leave at once; every other setting gets an encoder again.
    drop((stalled, reading));
    let deadline = std::time::Instant::now() + Duration::from_secs(30);
    let mut viewers = Vec::new();
    while viewers.len() < video::rects::MAX_GROUPS {
        let viewer = watch(addr, 50 + 5 * viewers.len() as u32).await;
        if viewer.status() == http::StatusCode::OK {
            viewers.push(viewer);
        } else {
            assert_eq!(viewer.status(), http::StatusCode::SERVICE_UNAVAILABLE);
            assert!(std::time::Instant::now() < deadline, "only {} encoders are free after the viewers left", viewers.len());
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }
    drop(viewers);
    stop(daemon, stop_daemon).await;
    std::fs::remove_dir_all(dir).unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn replay_runs_the_daemon_sequential() {
    tokio::time::timeout(Duration::from_secs(60), replay("0", 0)).await.expect("replay test timed out");
}

#[tokio::test(flavor = "multi_thread")]
async fn replay_runs_the_daemon_parallel() {
    tokio::time::timeout(Duration::from_secs(60), replay("3", 0)).await.expect("replay test timed out");
}

#[tokio::test]
async fn replay_of_an_empty_file_fails() {
    let dir = temp_dir("replay-empty");
    let recording = dir.join("empty.bin");
    std::fs::write(&recording, b"").unwrap();
    let options = usbkvm::parse_options(&["-l", "127.0.0.1:0", "--replay", recording.to_str().unwrap()]).unwrap();
    let error = usbkvm::run(options, None).await.unwrap_err();
    assert!(error.to_string().starts_with("No transfers in "), "{error}");
    std::fs::remove_dir_all(dir).unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn replay_publishes_the_mode_width_of_padded_lines() {
    tokio::time::timeout(Duration::from_secs(60), replay("3", 16)).await.expect("replay test timed out");
}
