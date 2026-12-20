//! Test server on the in-crate fakes, and a minimal HTTP/1.1 client.
#![allow(dead_code)]

use std::net::SocketAddr;
use std::sync::Arc;

use bytes::Bytes;
use http::{HeaderMap, Method, Request, Response, StatusCode};
use http_body_util::{BodyExt, Full};
use hyper::body::Incoming;
use hyper_util::rt::TokioIo;
use usbkvm::app::{App, Hooks, Parts};
use usbkvm::fake::{FakeHid, FakeScreen, FakeStats, FakeUsb, FakeVideo};

pub struct TestServer {
    pub app: Arc<App>,
    pub addrs: Vec<SocketAddr>,
    pub screen: Arc<FakeScreen>,
    pub hid: Arc<FakeHid>,
    pub usb: Arc<FakeUsb>,
    pub video: Arc<FakeVideo>,
    pub hooks: Hooks,
}

impl TestServer {
    pub async fn start(args: &[&str]) -> TestServer {
        Self::start_with_screen(args, 64, 48).await
    }

    pub async fn start_with_screen(args: &[&str], width: u32, height: u32) -> TestServer {
        let options = usbkvm::parse_options(args).expect("options");
        let screen = Arc::new(FakeScreen::new(width, height));
        let stats = Arc::new(FakeStats::default());
        let video = Arc::new(FakeVideo::new(screen.clone(), stats.clone()));
        let hid = Arc::new(FakeHid::with_screen(screen.clone()));
        let usb = Arc::new(FakeUsb::configured());
        let parts = Parts { screen: screen.clone(), video: video.clone(), hid: hid.clone(), usb: usb.clone(), stats };
        let (app, addrs) = usbkvm::start_server(&options, parts).await.expect("server");
        let hooks = Hooks::new(app.clone(), None);
        TestServer { app, addrs, screen, hid, usb, video, hooks }
    }

    pub fn addr(&self) -> SocketAddr {
        self.addrs[0]
    }

    pub async fn get(&self, path: &str) -> (StatusCode, HeaderMap, Bytes) {
        send(self.addr(), Method::GET, path, &[], None).await
    }

    pub async fn post_json(&self, path: &str, body: &str) -> (StatusCode, HeaderMap, Bytes) {
        send(self.addr(), Method::POST, path, &[("content-type", "application/json")], Some(body.as_bytes())).await
    }
}

pub fn text(b: &Bytes) -> String {
    String::from_utf8_lossy(b).into_owned()
}

pub fn header<'a>(h: &'a HeaderMap, name: &str) -> &'a str {
    h.get(name).map(|v| v.to_str().unwrap()).unwrap_or("")
}

/// One request on a new connection; the body gets a Content-Length when given.
pub async fn send(addr: SocketAddr, method: Method, path: &str, headers: &[(&str, &str)], body: Option<&[u8]>) -> (StatusCode, HeaderMap, Bytes) {
    let response = send_streaming(addr, method, path, headers, body).await;
    let (parts, body) = response.into_parts();
    let bytes = tokio::time::timeout(std::time::Duration::from_secs(30), body.collect())
        .await
        .unwrap_or_else(|_| panic!("body of {path} timed out"))
        .expect("body")
        .to_bytes();
    (parts.status, parts.headers, bytes)
}

pub async fn send_streaming(addr: SocketAddr, method: Method, path: &str, headers: &[(&str, &str)], body: Option<&[u8]>) -> Response<Incoming> {
    // A deadline, so a server that stops answering fails the test instead of hanging it.
    tokio::time::timeout(std::time::Duration::from_secs(30), send_streaming_inner(addr, method, path, headers, body))
        .await
        .unwrap_or_else(|_| panic!("request {path} timed out"))
}

async fn send_streaming_inner(addr: SocketAddr, method: Method, path: &str, headers: &[(&str, &str)], body: Option<&[u8]>) -> Response<Incoming> {
    let stream = tokio::net::TcpStream::connect(addr).await.expect("connect");
    let (mut sender, conn) = hyper::client::conn::http1::handshake(TokioIo::new(stream)).await.expect("handshake");
    tokio::spawn(conn);
    let mut req = Request::builder().method(method).uri(path).header("host", format!("{addr}"));
    for (k, v) in headers {
        req = req.header(*k, *v);
    }
    let req = req.body(Full::new(Bytes::copy_from_slice(body.unwrap_or_default()))).unwrap();
    sender.send_request(req).await.expect("request")
}

/// Reads at least `n` bytes of a streaming body.
pub async fn read_at_least(body: &mut Incoming, n: usize) -> Vec<u8> {
    let mut out = Vec::new();
    while out.len() < n {
        let frame = tokio::time::timeout(std::time::Duration::from_secs(10), body.frame()).await.expect("stream timed out");
        match frame {
            Some(Ok(f)) => {
                if let Ok(data) = f.into_data() {
                    out.extend_from_slice(&data);
                }
            }
            _ => break,
        }
    }
    out
}

pub fn temp_dir(name: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!("usbkvm-it-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// Writes a raw HTTP/1.1 request and returns the response head and as much body as arrives
/// before the server closes or 2 s pass.
pub async fn raw(addr: SocketAddr, request: &str) -> String {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let mut stream = tokio::net::TcpStream::connect(addr).await.unwrap();
    stream.write_all(request.as_bytes()).await.unwrap();
    let mut out = Vec::new();
    let mut buf = [0u8; 4096];
    loop {
        match tokio::time::timeout(std::time::Duration::from_secs(2), stream.read(&mut buf)).await {
            Ok(Ok(0)) | Ok(Err(_)) | Err(_) => break,
            Ok(Ok(n)) => {
                out.extend_from_slice(&buf[..n]);
                if out.windows(4).any(|w| w == b"\r\n\r\n") {
                    break;
                }
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}
