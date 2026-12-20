//! A mock of the `/kvm/*` API around a built web UI: the screen is a 1920x1080 gradient as
//! one JPEG rect, there is no H.264, and the state each view needs (USB, video, agents,
//! password, the setup network) is switched between views. `/test/screen-streams` says how
//! many screen streams are open.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

#[derive(Default)]
pub struct Flags {
    usb: AtomicBool,
    video_fails: AtomicBool,
    agents_paused: AtomicBool,
    password_set: AtomicBool,
    logged_out: AtomicBool,
    setup: AtomicBool,
    replug_allowed: AtomicBool,
    /// Screen streams open now.
    screen_streams: AtomicUsize,
}

#[derive(Clone, Default)]
pub struct State(Arc<Flags>);

impl State {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn set(&self, usb: bool, video_fails: bool, agents_paused: bool, password_set: bool, setup: bool, replug_allowed: bool) {
        self.0.setup.store(setup, Ordering::SeqCst);
        self.0.replug_allowed.store(replug_allowed, Ordering::SeqCst);
        self.0.usb.store(usb, Ordering::SeqCst);
        self.0.video_fails.store(video_fails, Ordering::SeqCst);
        self.0.agents_paused.store(agents_paused, Ordering::SeqCst);
        self.0.password_set.store(password_set, Ordering::SeqCst);
        self.0.logged_out.store(false, Ordering::SeqCst);
    }
}

/// The remote screen: a 1920x1080 diagonal gradient from #2b4a6f to #6a8f6e.
fn gradient_jpeg() -> Result<Vec<u8>, String> {
    let (width, height) = (1920usize, 1080usize);
    let (from, to) = ([0x2b, 0x4a, 0x6f], [0x6a, 0x8f, 0x6e]);
    let mut rgbx = vec![0u8; width * height * 4];
    for y in 0..height {
        for x in 0..width {
            let t = (x + y) as f64 / (width + height - 2) as f64;
            let pixel = &mut rgbx[(y * width + x) * 4..][..4];
            for c in 0..3 {
                pixel[c] = (from[c] as f64 + (to[c] as f64 - from[c] as f64) * t).round() as u8;
            }
        }
    }
    let mut compressor = video::jpeg::Compressor::new(80, video::jpeg::Subsampling::S420).map_err(|e| e.to_string())?;
    let mut jpeg = Vec::new();
    compressor.compress_rgbx(&rgbx, width, width * 4, height, &mut jpeg, None).map_err(|e| e.to_string())?;
    Ok(jpeg)
}

fn media_type(path: &Path) -> &'static str {
    match path.extension().and_then(|e| e.to_str()).unwrap_or_default() {
        "html" => "text/html",
        "css" => "text/css",
        "js" => "text/javascript",
        "json" => "application/json",
        "svg" => "image/svg+xml",
        "wasm" => "application/wasm",
        _ => "application/octet-stream",
    }
}

/// Serves `dist` and the mock API on a free local port; returns its origin.
pub fn serve(dist: PathBuf, state: State) -> Result<String, String> {
    let jpeg = Arc::new(gradient_jpeg()?);
    let listener = TcpListener::bind("127.0.0.1:0").map_err(|e| e.to_string())?;
    let origin = format!("http://{}", listener.local_addr().map_err(|e| e.to_string())?);
    std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            let (dist, state, jpeg) = (dist.clone(), state.clone(), jpeg.clone());
            std::thread::spawn(move || {
                let _ = handle(stream, &dist, &state, &jpeg);
            });
        }
    });
    Ok(origin)
}

fn respond(stream: &mut TcpStream, status: &str, content_type: Option<&str>, body: &[u8]) -> std::io::Result<()> {
    let mut head = format!("HTTP/1.1 {status}\r\nConnection: close\r\nContent-Length: {}\r\n", body.len());
    if let Some(kind) = content_type {
        head.push_str(&format!("Content-Type: {kind}\r\n"));
    }
    head.push_str("\r\n");
    stream.write_all(head.as_bytes())?;
    stream.write_all(body)
}

fn handle(mut stream: TcpStream, dist: &Path, state: &State, jpeg: &[u8]) -> std::io::Result<()> {
    let mut reader = BufReader::new(stream.try_clone()?);
    let mut request_line = String::new();
    reader.read_line(&mut request_line)?;
    let mut length = 0;
    let mut line = String::new();
    loop {
        line.clear();
        if reader.read_line(&mut line)? == 0 || line == "\r\n" {
            break;
        }
        if let Some((name, value)) = line.split_once(':')
            && name.eq_ignore_ascii_case("content-length")
        {
            length = value.trim().parse().unwrap_or(0);
        }
    }
    let mut body = vec![0; length];
    reader.read_exact(&mut body)?;

    let mut parts = request_line.split_whitespace();
    let (method, target) = (parts.next().unwrap_or_default(), parts.next().unwrap_or("/"));
    let (path, query) = target.split_once('?').unwrap_or((target, ""));
    let flags = &state.0;
    let json = |stream: &mut TcpStream, value: Value| respond(stream, "200 OK", Some("application/json"), value.to_string().as_bytes());

    match path {
        "/kvm/screen.webrtc" => respond(&mut stream, "404 Not Found", None, b""),
        "/kvm/screen.mjpeg" if flags.video_fails.load(Ordering::SeqCst) => respond(&mut stream, "503 Service Unavailable", None, b""),
        "/kvm/screen.mjpeg" => {
            // One rect with the whole screen, then the stream stays open (until the page stops it).
            struct Open<'a>(&'a AtomicUsize);
            impl Drop for Open<'_> {
                fn drop(&mut self) {
                    self.0.fetch_sub(1, Ordering::SeqCst);
                }
            }
            flags.screen_streams.fetch_add(1, Ordering::SeqCst);
            let _open = Open(&flags.screen_streams);
            let header = video::wire::rect_header(1920, 1080, 0, 0, jpeg.len());
            stream.write_all(b"HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Type: image/mjpeg+rects\r\n\r\n")?;
            stream.write_all(&header)?;
            stream.write_all(jpeg)?;
            stream.flush()?;
            let mut byte = [0];
            while stream.read(&mut byte)? > 0 {}
            Ok(())
        }
        // For the checks, not the API: how many screen streams are open.
        "/test/screen-streams" => json(&mut stream, json!(flags.screen_streams.load(Ordering::SeqCst))),
        "/kvm/usb/state" => json(&mut stream, json!({"attached": flags.usb.load(Ordering::SeqCst), "absoluteMouse": true})),
        "/kvm/logout" if method == "POST" => {
            flags.logged_out.store(true, Ordering::SeqCst);
            respond(&mut stream, "204 No Content", None, b"")
        }
        "/kvm/info" if flags.logged_out.load(Ordering::SeqCst) => respond(&mut stream, "401 Unauthorized", None, b""),
        "/kvm/info" => json(
            &mut stream,
            json!({
                "keyboardLayout": "kbdusx",
                "replugAllowed": flags.replug_allowed.load(Ordering::SeqCst),
                "agents": {"paused": flags.agents_paused.load(Ordering::SeqCst), "active": false},
                "passwordAvailable": true,
                "passwordSet": flags.password_set.load(Ordering::SeqCst),
                "wifiAvailable": true,
                "setupNetwork": flags.setup.load(Ordering::SeqCst),
            }),
        ),
        "/kvm/wifi/scan" => json(
            &mut stream,
            json!({"networks": [
                {"ssid": "Studio", "signal": 92, "secured": true, "saved": false},
                {"ssid": "Workshop Guest", "signal": 61, "secured": true, "saved": false},
                {"ssid": "Cafe Guest", "signal": 34, "secured": false, "saved": false},
                {"ssid": "Office", "signal": 18, "secured": true, "saved": true},
            ]}),
        ),
        "/kvm/wifi" => json(
            &mut stream,
            json!({"networks": [{"id": "u1", "ssid": "Studio", "connected": true}, {"id": "u2", "ssid": "Workshop Guest", "connected": false}]}),
        ),
        "/kvm/keyboard/leds" => json(&mut stream, json!({"numLock": true, "capsLock": true, "scrollLock": false, "compose": false, "kana": false})),
        "/kvm/events" if !query.contains("queueId=") => json(&mut stream, json!({"queueId": "test"})),
        "/kvm/events" => {
            // A long poll that ends empty after 25 s, or when the page goes.
            stream.set_read_timeout(Some(Duration::from_millis(200)))?;
            let deadline = Instant::now() + Duration::from_secs(25);
            let mut byte = [0];
            while Instant::now() < deadline {
                match stream.read(&mut byte) {
                    Ok(0) => return Ok(()),
                    Ok(_) => {}
                    Err(e) if matches!(e.kind(), std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut) => {}
                    Err(e) => return Err(e),
                }
            }
            respond(&mut stream, "204 No Content", None, b"")
        }
        _ if method == "POST" && path.starts_with("/kvm/") => respond(&mut stream, "204 No Content", None, b""),
        _ => {
            let relative = Path::new(path.trim_start_matches('/'));
            if relative.components().any(|c| !matches!(c, Component::Normal(_))) {
                return respond(&mut stream, "404 Not Found", None, b"");
            }
            let file = dist.join(relative);
            match std::fs::read(&file) {
                Ok(content) if file.is_file() => respond(&mut stream, "200 OK", Some(media_type(&file)), &content),
                _ => respond(&mut stream, "404 Not Found", None, b""),
            }
        }
    }
}
