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
            for (a, v) in [(0x0f, WIDTH >> 8), (0x10, WIDTH & 0xff), (0x17, HEIGHT >> 8), (0x18, HEIGHT & 0xff)] {
                reg(&mut t, a, v as u8);
            }
            for a in 0x20..0x23 {
                reg(&mut t, a, 0); // base 0
            }
            // Line stride in bytes (0: twice the width).
            let stride_bytes = if padding == 0 { 0 } else { stride as u32 * 2 };
            for (i, a) in (0x23..0x26).enumerate() {
                reg(&mut t, a, (stride_bytes >> (16 - 8 * i)) as u8);
            }
        }
        // Fill16: target, total, then one run of `total` pixels.
        let target = y as u32 * stride as u32 * 2;
        t.extend([0xaf, 0x69, (target >> 16) as u8, (target >> 8) as u8, target as u8, WIDTH as u8, WIDTH as u8]);
        t.extend(color(y).to_be_bytes());
        reg(&mut t, 0xff, 1);
        data.extend_from_slice(&(y as i64 * 50_000).to_le_bytes()); // every 5 ms
        data.extend_from_slice(&(t.len() as i32).to_le_bytes());
        data.extend_from_slice(&t);
    }
    std::fs::write(path, data).unwrap();
}

async fn get(addr: std::net::SocketAddr, path: &str, headers: &[(&str, &str)]) -> (http::StatusCode, http::HeaderMap, bytes::Bytes) {
    send(addr, http::Method::GET, path, headers, None).await
}

async fn replay(workers: &str, padding: u16) {
    let dir = temp_dir(&format!("replay-{workers}-{padding}"));
    let recording = dir.join("rec.bin");
    write_recording(&recording, padding);
    let port = std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
    let listen = format!("127.0.0.1:{port}");
    let options = usbkvm::parse_options(&["-l", &listen, "--replay", recording.to_str().unwrap(), "--attach", "--decode-workers", workers]).unwrap();
    let (stop_tx, stop_rx) = tokio::sync::oneshot::channel::<()>();
    let daemon = tokio::spawn(usbkvm::run_until(options, None, async move {
        let _ = stop_rx.await;
    }));

    let addr: std::net::SocketAddr = listen.parse().unwrap();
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
    assert!(!daemon.is_finished());
    stop_tx.send(()).unwrap();
    tokio::time::timeout(Duration::from_secs(5), daemon).await.expect("daemon stops").unwrap().unwrap();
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
