//! A mock of the `/kvm/*` API around a built web UI: the screen is a 1920x1080 gradient as
//! one JPEG rect, and the state each view needs (USB, video, agents, password, the setup
//! network) is switched between views. H.264 is off unless a check turns it on; the page
//! itself then plays the server's side of WebRTC ([`H264_PEER`]). `/test/screen-streams`
//! says how many screen streams are open. The input it gets is kept, and requests fail on
//! demand.

use std::collections::HashMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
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
    /// The Caps Lock LED of the remote computer (the views show it lit).
    caps_lock: AtomicBool,
    h264: AtomicBool,
    /// The API closes every connection without an answer.
    down: AtomicBool,
    /// The USB state answers detached before the first event queue, an error until the
    /// second one, and what it is from then on.
    first_refresh_fails: AtomicBool,
    /// Event queues made since the last `set`.
    queues: AtomicUsize,
    /// Screen streams open now.
    screen_streams: AtomicUsize,
    /// Raised to end the screen streams open now.
    streams_ended: AtomicUsize,
    /// Requests per path since the last `set`.
    requests: Mutex<HashMap<String, usize>>,
    /// The bodies of the `/kvm/keyboard` and `/kvm/pointer` requests, with their paths.
    input: Mutex<Vec<(String, Value)>>,
    /// A path and how many of its next requests fail.
    fail: Mutex<(String, u32)>,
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
        self.0.caps_lock.store(true, Ordering::SeqCst);
        self.0.h264.store(false, Ordering::SeqCst);
        self.0.down.store(false, Ordering::SeqCst);
        self.0.first_refresh_fails.store(false, Ordering::SeqCst);
        self.0.queues.store(0, Ordering::SeqCst);
        self.0.requests.lock().unwrap().clear();
        self.fail_next("", 0);
        self.clear_input();
    }

    pub fn set_video_fails(&self, fails: bool) {
        self.0.video_fails.store(fails, Ordering::SeqCst);
    }

    pub fn set_caps_lock(&self, on: bool) {
        self.0.caps_lock.store(on, Ordering::SeqCst);
    }

    pub fn set_h264(&self, on: bool) {
        self.0.h264.store(on, Ordering::SeqCst);
    }

    pub fn set_down(&self, down: bool) {
        self.0.down.store(down, Ordering::SeqCst);
    }

    pub fn fail_first_refresh(&self) {
        self.0.first_refresh_fails.store(true, Ordering::SeqCst);
    }

    /// Ends this browser's session: the API answers 401 from now on.
    pub fn log_out(&self) {
        self.0.logged_out.store(true, Ordering::SeqCst);
    }

    pub fn end_streams(&self) {
        self.0.streams_ended.fetch_add(1, Ordering::SeqCst);
    }

    pub fn screen_streams(&self) -> usize {
        self.0.screen_streams.load(Ordering::SeqCst)
    }

    /// Requests for `path` since the last `set`, unanswered ones included.
    pub fn requests(&self, path: &str) -> usize {
        self.0.requests.lock().unwrap().get(path).copied().unwrap_or(0)
    }

    /// The `list` ("keys" or "events") of every request to `path` that did not fail, in order.
    pub fn input(&self, path: &str, list: &str) -> Vec<Value> {
        let input = self.0.input.lock().unwrap();
        input.iter().filter(|(p, _)| p == path).flat_map(|(_, body)| body[list].as_array().cloned().unwrap_or_default()).collect()
    }

    pub fn clear_input(&self) {
        self.0.input.lock().unwrap().clear();
    }

    /// Fails the next `count` requests to `path`.
    pub fn fail_next(&self, path: &str, count: u32) {
        *self.0.fail.lock().unwrap() = (path.to_owned(), count);
    }

    /// Whether a request to `path` is one to fail.
    fn fails(&self, path: &str) -> bool {
        let mut fail = self.0.fail.lock().unwrap();
        let fails = fail.0 == path && fail.1 > 0;
        fail.1 -= u32::from(fails);
        fails
    }
}

/// A script for the page: answers the viewer's WebRTC offer with an H.264 track of a canvas
/// when the mock accepts it. The mock's response is passed on after the answer, so the
/// session ends when the mock or the viewer ends the request, as with the daemon.
pub const H264_PEER: &str = r#"(() => {
  const fetchReal = window.fetch;
  window.fetch = async (url, init) => {
    const response = await fetchReal(url, init);
    if (url !== '/kvm/screen.webrtc' || !response.ok) return response;
    const canvas = Object.assign(document.createElement('canvas'), {width: 640, height: 360}), g = canvas.getContext('2d');
    let n = 0;
    const timer = setInterval(() => { g.fillStyle = `hsl(${n++ % 360} 80% 50%)`; g.fillRect(0, 0, 640, 360); }, 50);
    const pc = window.h264Peer = new RTCPeerConnection();
    const stop = () => { clearInterval(timer); pc.close(); };
    init.signal.addEventListener('abort', stop);
    await pc.setRemoteDescription({type: 'offer', sdp: JSON.parse(init.body).sdp});
    const media = canvas.captureStream();
    pc.addTrack(media.getTracks()[0], media);
    await pc.setLocalDescription();
    while (pc.iceGatheringState !== 'complete') await new Promise(done => pc.addEventListener('icegatheringstatechange', done, {once: true}));
    const sdp = new TextEncoder().encode(pc.localDescription.sdp), answer = new Uint8Array(4 + sdp.length);
    new DataView(answer.buffer).setUint32(0, sdp.length, true);
    answer.set(sdp, 4);
    const body = response.body.pipeThrough(new TransformStream({start: c => c.enqueue(answer), flush: stop}));
    return new Response(body, {headers: response.headers});
  };
})()"#;

/// Keeps a screen stream open until the page stops it or a check ends it.
fn hold_stream(stream: &mut TcpStream, flags: &Flags) -> std::io::Result<()> {
    let ended = flags.streams_ended.load(Ordering::SeqCst);
    stream.set_read_timeout(Some(Duration::from_millis(50)))?;
    let mut byte = [0];
    while flags.streams_ended.load(Ordering::SeqCst) == ended {
        match stream.read(&mut byte) {
            Ok(0) => break,
            Ok(_) => {}
            Err(e) if matches!(e.kind(), std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut) => {}
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

/// Counts an open screen stream while it lives.
struct Open<'a>(&'a AtomicUsize);

impl<'a> Open<'a> {
    fn new(streams: &'a AtomicUsize) -> Self {
        streams.fetch_add(1, Ordering::SeqCst);
        Self(streams)
    }
}

impl Drop for Open<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

/// The remote screen as a `data:` URL: a 1920x1080 diagonal gradient, encoded by Chrome.
pub const SCREEN_JPEG: &str = "(() => { const c = Object.assign(document.createElement('canvas'), {width: 1920, height: 1080}), x = c.getContext('2d'), \
     g = x.createLinearGradient(0, 0, 1920, 1080); g.addColorStop(0, '#2b4a6f'); g.addColorStop(1, '#6a8f6e'); \
     x.fillStyle = g; x.fillRect(0, 0, 1920, 1080); return c.toDataURL('image/jpeg', 0.8); })()";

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
pub fn serve(dist: PathBuf, state: State, jpeg: Vec<u8>) -> Result<String, String> {
    let jpeg = Arc::new(jpeg);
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

    *flags.requests.lock().unwrap().entry(path.to_owned()).or_default() += 1;
    let api = path.starts_with("/kvm/") && !dist.join(path.trim_start_matches('/')).is_file();
    if api && flags.down.load(Ordering::SeqCst) {
        return Ok(());
    } else if api && path != "/kvm/logout" && flags.logged_out.load(Ordering::SeqCst) {
        return respond(&mut stream, "401 Unauthorized", None, b"");
    }

    if state.fails(path) {
        return respond(&mut stream, "500 Internal Server Error", None, b"");
    }
    match path {
        "/kvm/screen.webrtc" if flags.h264.load(Ordering::SeqCst) => {
            let _open = Open::new(&flags.screen_streams);
            stream.write_all(b"HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Type: application/x-usbkvm-webrtc\r\n\r\n")?;
            hold_stream(&mut stream, flags)
        }
        "/kvm/keyboard" | "/kvm/pointer" if method == "POST" => {
            let body = serde_json::from_slice(&body).unwrap_or_default();
            flags.input.lock().unwrap().push((path.to_owned(), body));
            respond(&mut stream, "204 No Content", None, b"")
        }
        "/kvm/screen.webrtc" => respond(&mut stream, "404 Not Found", None, b""),
        "/kvm/screen.mjpeg" if flags.video_fails.load(Ordering::SeqCst) => respond(&mut stream, "503 Service Unavailable", None, b""),
        "/kvm/screen.mjpeg" => {
            // One rect with the whole screen, then the stream stays open (until the page stops it).
            let _open = Open::new(&flags.screen_streams);
            // The rect record (docs: Wire bytes): screen size, position, length.
            let mut header: Vec<u8> = [1920u16, 1080, 0, 0].iter().flat_map(|v| v.to_le_bytes()).collect();
            header.extend((jpeg.len() as u32).to_le_bytes());
            stream.write_all(b"HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Type: image/mjpeg+rects\r\n\r\n")?;
            stream.write_all(&header)?;
            stream.write_all(jpeg)?;
            stream.flush()?;
            hold_stream(&mut stream, flags)
        }
        // For the checks, not the API: how many screen streams are open.
        "/test/screen-streams" => json(&mut stream, json!(flags.screen_streams.load(Ordering::SeqCst))),
        "/kvm/usb/state" if flags.first_refresh_fails.load(Ordering::SeqCst) && flags.queues.load(Ordering::SeqCst) < 2 => {
            if flags.queues.load(Ordering::SeqCst) == 0 {
                json(&mut stream, json!({"attached": false, "absoluteMouse": true}))
            } else {
                respond(&mut stream, "500 Internal Server Error", None, b"")
            }
        }
        "/kvm/usb/state" => json(&mut stream, json!({"attached": flags.usb.load(Ordering::SeqCst), "absoluteMouse": true})),
        "/kvm/logout" if method == "POST" => {
            flags.logged_out.store(true, Ordering::SeqCst);
            respond(&mut stream, "204 No Content", None, b"")
        }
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
        // The daemon's check of a password that is too short; the others are saved and tried.
        "/kvm/wifi/add" if serde_json::from_slice::<Value>(&body).is_ok_and(|b| b["password"].as_str().is_some_and(|p| (1..8).contains(&p.len()))) => {
            respond(&mut stream, "400 Bad Request", Some("text/plain"), b"A Wi-Fi password has 8 to 63 characters")
        }
        "/kvm/wifi" => json(
            &mut stream,
            json!({"networks": [{"id": "u1", "ssid": "Studio", "connected": true}, {"id": "u2", "ssid": "Workshop Guest", "connected": false}]}),
        ),
        "/kvm/keyboard/leds" => json(
            &mut stream,
            json!({"numLock": true, "capsLock": flags.caps_lock.load(Ordering::SeqCst), "scrollLock": false, "compose": false, "kana": false}),
        ),
        "/kvm/events" if !query.contains("queueId=") => {
            flags.queues.fetch_add(1, Ordering::SeqCst);
            json(&mut stream, json!({"queueId": "test"}))
        }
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
