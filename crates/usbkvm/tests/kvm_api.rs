//! Routing and the `/kvm/*` API the web UI uses: status codes, bodies and redirects.

mod common;

use common::*;
use http::{Method, StatusCode};
use usbkvm::backend::{HidFunction, UdcState};

#[tokio::test]
async fn routing_redirects_assets_and_methods() {
    let s = TestServer::start(&["-l", "127.0.0.1:0"]).await;

    for path in ["/", "/kvm", "/KVM/", "//kvm//"] {
        let (status, headers, _) = s.get(path).await;
        assert_eq!(status, StatusCode::FOUND, "{path}");
        assert_eq!(header(&headers, "location"), "/kvm/viewer.html");
    }
    let (status, _, _) = send(s.addr(), Method::POST, "/", &[], None).await;
    assert_eq!(status, StatusCode::METHOD_NOT_ALLOWED);

    let (status, headers, body) = s.get("/kvm/viewer.html").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(header(&headers, "content-type"), "text/html; charset=utf-8");
    assert!(header(&headers, "last-modified").ends_with(" GMT"));
    assert_eq!(header(&headers, "content-length"), body.len().to_string());
    assert!(text(&body).contains("viewer.js"));
    assert!(headers.get("server").is_none());

    let (status, headers, _) = s.get("/KVM/Viewer.JS").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(header(&headers, "content-type"), "application/javascript; charset=utf-8");
    let (_, headers, _) = s.get("/kvm/x-cursor.svg").await;
    assert_eq!(header(&headers, "content-type"), "image/svg+xml; charset=utf-8");
    // The web UI: exactly application/wasm, which streaming compilation needs.
    let (status, headers, body) = s.get("/kvm/viewer_bg.wasm").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(header(&headers, "content-type"), "application/wasm");
    assert!(body.starts_with(b"\0asm"));

    let (status, _, _) = send(s.addr(), Method::HEAD, "/kvm/viewer.html", &[], None).await;
    assert_eq!(status, StatusCode::METHOD_NOT_ALLOWED);
    let (status, _, _) = s.get("/nope").await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    // API paths: case-insensitive, slashes trimmed, wrong method 405.
    let (status, _, _) = s.get("/kvm/keyboard").await;
    assert_eq!(status, StatusCode::METHOD_NOT_ALLOWED);
    let (status, _, _) = s.get("//KVM/Keyboard/LEDS//").await;
    assert_eq!(status, StatusCode::OK);
    let (status, _, _) = send(s.addr(), Method::PUT, "/kvm/usb/state", &[], None).await;
    assert_eq!(status, StatusCode::METHOD_NOT_ALLOWED);
}

#[tokio::test]
async fn assets_come_gzipped_and_revalidate_with_304() {
    let s = TestServer::start(&["-l", "127.0.0.1:0"]).await;
    let (status, plain, body) = s.get("/kvm/viewer_bg.wasm").await;
    assert_eq!(status, StatusCode::OK);
    assert!(plain.get("content-encoding").is_none());
    assert!(body.starts_with(b"\0asm"));

    let gzip = [("accept-encoding", "gzip, deflate, br")];
    let (status, headers, gz) = send(s.addr(), Method::GET, "/kvm/viewer_bg.wasm", &gzip, None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(header(&headers, "content-encoding"), "gzip");
    assert_eq!(header(&headers, "content-type"), "application/wasm");
    assert_eq!(header(&headers, "vary"), "Accept-Encoding");
    assert!(gz.len() * 2 < body.len(), "{} of {}", gz.len(), body.len());
    let mut unzipped = Vec::new();
    std::io::Read::read_to_end(&mut flate2::read::GzDecoder::new(&gz[..]), &mut unzipped).unwrap();
    assert_eq!(unzipped, body);
    let (_, refused, _) = send(s.addr(), Method::GET, "/kvm/viewer_bg.wasm", &[("accept-encoding", "gzip;q=0")], None).await;
    assert!(refused.get("content-encoding").is_none());

    // The same version again: 304 without a body, by ETag or by date.
    let etag = header(&headers, "etag").to_owned();
    assert_ne!(etag, header(&plain, "etag"));
    let (status, _, body) = send(s.addr(), Method::GET, "/kvm/viewer_bg.wasm", &[gzip[0], ("if-none-match", &etag)], None).await;
    assert_eq!(status, StatusCode::NOT_MODIFIED);
    assert!(body.is_empty());
    let (status, _, _) = send(s.addr(), Method::GET, "/kvm/viewer_bg.wasm", &[("if-none-match", "\"other\"")], None).await;
    assert_eq!(status, StatusCode::OK);
    let modified = header(&plain, "last-modified").to_owned();
    let (status, _, _) = send(s.addr(), Method::GET, "/kvm/viewer.html", &[("if-modified-since", &modified)], None).await;
    assert_eq!(status, StatusCode::NOT_MODIFIED);
    let (status, _, _) = send(s.addr(), Method::GET, "/kvm/viewer.html", &[("if-modified-since", "Thu, 01 Jan 1998 00:00:00 GMT")], None).await;
    assert_eq!(status, StatusCode::OK);
}

#[tokio::test]
async fn web_dir_takes_precedence() {
    let dir = temp_dir("web-dir");
    std::fs::create_dir_all(dir.join("kvm")).unwrap();
    std::fs::write(dir.join("kvm/viewer.html"), "<p>mine</p>").unwrap();
    std::fs::write(dir.join("extra.css"), "p{}").unwrap();
    let s = TestServer::start(&["-l", "127.0.0.1:0", "--web-dir", dir.to_str().unwrap()]).await;

    let (status, headers, body) = s.get("/kvm/viewer.html").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(text(&body), "<p>mine</p>");
    assert_eq!(header(&headers, "content-type"), "text/html; charset=utf-8");
    let (_, headers, _) = s.get("/extra.css").await;
    assert_eq!(header(&headers, "content-type"), "text/css; charset=utf-8");
    // A .gz copy next to a file is what gzip clients get.
    std::fs::write(dir.join("extra.css.gz"), b"zipped").unwrap();
    let (_, headers, body) = send(s.addr(), Method::GET, "/extra.css", &[("accept-encoding", "gzip")], None).await;
    assert_eq!((header(&headers, "content-encoding"), header(&headers, "content-type"), &body[..]), ("gzip", "text/css; charset=utf-8", &b"zipped"[..]));
    let (_, headers, body) = s.get("/extra.css").await;
    assert_eq!((header(&headers, "content-encoding"), &body[..]), ("", &b"p{}"[..]));
    // Still embedded when the directory lacks the file.
    let (status, _, _) = s.get("/kvm/viewer.js").await;
    assert_eq!(status, StatusCode::OK);
    let (status, _, _) = s.get("/../Cargo.toml").await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (status, _, _) = send(s.addr(), Method::POST, "/extra.css", &[], None).await;
    assert_eq!(status, StatusCode::METHOD_NOT_ALLOWED);
    std::fs::remove_dir_all(dir).unwrap();
}

#[tokio::test]
async fn keyboard_body_limits_and_validation() {
    let s = TestServer::start(&["-l", "127.0.0.1:0"]).await;

    let chunked = raw(s.addr(), "POST /kvm/keyboard HTTP/1.1\r\nHost: 127.0.0.1\r\nTransfer-Encoding: chunked\r\n\r\n0\r\n\r\n").await;
    assert!(chunked.starts_with("HTTP/1.1 411"), "{chunked}");
    let empty = raw(s.addr(), "POST /kvm/keyboard HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Length: 0\r\n\r\n").await;
    assert!(empty.starts_with("HTTP/1.1 400"), "{empty}");
    let big = raw(s.addr(), "POST /kvm/keyboard HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Length: 65537\r\n\r\n").await;
    assert!(big.starts_with("HTTP/1.1 413"), "{big}");

    let (status, headers, body) = s.post_json("/kvm/keyboard", "{").await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(header(&headers, "content-type"), "text/plain");
    assert!(!body.is_empty());

    let (status, _, body) = s.post_json("/kvm/keyboard", "null").await;
    assert_eq!((status, body.len()), (StatusCode::BAD_REQUEST, 0));

    for (json, error) in [
        (r#"{"keys":[]}"#, "Keys cannot be empty"),
        (r#"{"keys":[null]}"#, "Key cannot be null"),
        (r#"{"keys":[{"scanCode":0,"isDown":true}]}"#, "Invalid scan code"),
    ] {
        let (status, _, body) = s.post_json("/kvm/keyboard", json).await;
        assert_eq!((status, text(&body).as_str()), (StatusCode::BAD_REQUEST, error), "{json}");
    }
    for json in [
        r#"{"keys":[{"scanCode":4,"isDown":true}],"extra":1}"#,
        r#"{"keys":[{"scanCode":4}]}"#,
        r#"{"keys":[{"scanCode":"4","isDown":true}]}"#,
        r#"{"keys":[{"scanCode":256,"isDown":true}]}"#,
        r#"{"keys":[{"ScanCode":4,"isDown":true}]}"#,
        r#"{"keys":[{"scanCode":4,"isDown":true}],"reset":null}"#,
        r#"{"keys":null}"#,
    ] {
        let (status, headers, _) = s.post_json("/kvm/keyboard", json).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{json}");
        assert_eq!(header(&headers, "content-type"), "text/plain", "{json}");
    }

    let (status, _, body) =
        s.post_json("/kvm/keyboard", r#"{"keys":[{"scanCode":4,"isDown":true},{"scanCode":4,"isDown":false,"delay":1}],"reset":true}"#).await;
    assert_eq!((status, body.len()), (StatusCode::NO_CONTENT, 0));
    assert_eq!(s.hid.take(HidFunction::Keyboard), vec![vec![0, 0, 4, 0, 0, 0, 0, 0], vec![0; 8]]);

    s.hid.set_fail_writes(true);
    let (status, _, _) = s.post_json("/kvm/keyboard", r#"{"keys":[{"scanCode":5,"isDown":true}]}"#).await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
}

#[tokio::test]
async fn pointer_events() {
    let s = TestServer::start(&["-l", "127.0.0.1:0"]).await;

    let (status, _, body) = s.post_json("/kvm/pointer", r#"{"type":"AbsoluteMouse","events":[{"x":1}]}"#).await;
    assert_eq!((status, text(&body).as_str()), (StatusCode::BAD_REQUEST, "x and y must be given together"));
    let (status, _, body) = s.post_json("/kvm/pointer", r#"{"type":"AbsoluteMouse","events":[]}"#).await;
    assert_eq!((status, text(&body).as_str()), (StatusCode::BAD_REQUEST, "Events cannot be empty"));
    let (status, _, body) = s.post_json("/kvm/pointer", r#"{"type":"AbsoluteMouse","events":[null]}"#).await;
    assert_eq!((status, text(&body).as_str()), (StatusCode::BAD_REQUEST, "Event cannot be null"));
    let (status, _, _) = s.post_json("/kvm/pointer", r#"{"type":5,"events":[{}]}"#).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let (status, _, _) = s.post_json("/kvm/pointer", r#"{"events":[{}]}"#).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);

    let (status, _, _) = s.post_json("/kvm/pointer", r#"{"type":"AbsoluteMouse","events":[{"x":32,"y":24,"left":true},{"left":false,"wheel":-2}]}"#).await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    assert_eq!(s.hid.take(HidFunction::AbsoluteMouse), vec![vec![1, 1, 0xFF, 0x3F, 0xFF, 0x3F], vec![1, 0, 0xFF, 0x3F, 0xFF, 0x3F], vec![2, 0xFE]]);

    // Switching to the relative mouse re-plugs the device: refused while the host uses the display.
    let (status, _, body) = s.post_json("/kvm/pointer", r#"{"type":"BootMouse","events":[{"x":-3,"y":2,"right":true}]}"#).await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert!(text(&body).contains("--allow-replug"), "{}", text(&body));
    assert!(s.hid.take(HidFunction::BootMouse).is_empty());
    assert_eq!(s.hid.switches(), 0);
    assert!(s.app.hid.absolute_mouse_active());

    // With --allow-replug only an explicit change (switch, as the web UI's menu sends) switches;
    // ordinary events and resets from a tab that still shows the other type do not.
    let s = TestServer::start(&["-l", "127.0.0.1:0", "--allow-replug"]).await;
    let (_, _, body) = s.get("/kvm/events").await;
    let queue = serde_json::from_slice::<serde_json::Value>(&body).unwrap()["queueId"].as_str().unwrap().to_owned();
    let (status, _, _) = s.post_json("/kvm/pointer", r#"{"type":"BootMouse","events":[{"x":-3,"y":2,"right":true}]}"#).await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(s.hid.switches(), 0);
    let (status, _, _) = s.post_json("/kvm/pointer", r#"{"type":"BootMouse","events":[{"x":-3,"y":2,"right":true}],"reset":true}"#).await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(s.hid.switches(), 0);
    let (status, _, _) = s.post_json("/kvm/pointer", r#"{"type":"BootMouse","events":[{"x":-3,"y":2,"right":true}],"reset":true,"switch":true}"#).await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    assert_eq!(s.hid.take(HidFunction::BootMouse), vec![vec![2, 0xFD, 2, 0]]);
    assert!(!s.app.hid.absolute_mouse_active());
    assert_eq!(s.hid.switches(), 1);
    // The web UI learns the new mouse type.
    let (_, _, body) = s.get(&format!("/kvm/events?queueId={queue}")).await;
    assert_eq!(text(&body), r#"[{"type":"usb/state","attached":false,"absoluteMouse":false}]"#);
    let (_, _, body) = s.get("/kvm/usb/state").await;
    assert_eq!(text(&body), r#"{"attached":true,"absoluteMouse":false}"#);
}

#[tokio::test]
async fn keyboard_leds_and_events() {
    let s = TestServer::start(&["-l", "127.0.0.1:0"]).await;

    let (status, headers, body) = s.get("/kvm/keyboard/leds").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(header(&headers, "content-type"), "application/json; charset=utf-8");
    assert_eq!(text(&body), r#"{"numLock":false,"capsLock":false,"scrollLock":false,"compose":false,"kana":false}"#);

    let (status, _, body) = s.get("/kvm/events").await;
    assert_eq!(status, StatusCode::OK);
    let created: serde_json::Value = serde_json::from_slice(&body).unwrap();
    let queue = created["queueId"].as_str().unwrap().to_owned();
    assert_eq!(text(&body), format!(r#"{{"queueId":"{queue}"}}"#));

    s.hooks.keyboard_leds(0b11);
    s.hooks.usb_state(UdcState::NotAttached); // already "not attached": no event
    let (status, _, body) = s.get(&format!("/kvm/events?queueId={queue}")).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(text(&body), r#"[{"type":"keyboard/leds","numLock":true,"capsLock":true,"scrollLock":false,"compose":false,"kana":false}]"#);
    let (_, _, body) = s.get("/kvm/keyboard/leds").await;
    assert_eq!(text(&body), r#"{"numLock":true,"capsLock":true,"scrollLock":false,"compose":false,"kana":false}"#);

    // A waiting poll gets the next event.
    let addr = s.addr();
    let q = queue.clone();
    let poll = tokio::spawn(async move { send(addr, Method::GET, &format!("/kvm/events?QUEUEID={q}"), &[], None).await });
    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    s.hooks.usb_state(UdcState::Configured);
    let (status, _, body) = poll.await.unwrap();
    assert_eq!((status, text(&body).as_str()), (StatusCode::OK, r#"[{"type":"usb/state","attached":true,"absoluteMouse":true}]"#));

    let (status, _, _) = s.get("/kvm/events?queueId=nope").await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let (status, _, body) = s.get("/kvm/events?queueId=6f9619ff-8b86-d011-b42d-00c04fc964ff").await;
    assert_eq!(status, StatusCode::OK);
    assert!(text(&body).starts_with(r#"{"queueId":"#));
    let (_, _, body) = s.get("/kvm/events?queueId=").await;
    assert!(text(&body).starts_with(r#"{"queueId":"#));
}

#[tokio::test]
async fn usb_state_attach_detach() {
    let s = TestServer::start(&["-l", "127.0.0.1:0"]).await;
    let (status, _, body) = s.get("/kvm/usb/state").await;
    assert_eq!((status, text(&body).as_str()), (StatusCode::OK, r#"{"attached":true,"absoluteMouse":true}"#));
    // Disconnecting while the host uses the display needs --allow-replug.
    let (status, _, body) = send(s.addr(), Method::POST, "/kvm/usb/detach?timeout=1000", &[], None).await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert!(text(&body).contains("--allow-replug"));
    assert!(s.usb.calls.lock().unwrap().is_empty());
    let (_, _, body) = s.get("/kvm/info").await;
    assert_eq!(
        text(&body),
        r#"{"keyboardLayout":"kbdus","replugAllowed":false,"agents":{"paused":false,"active":false},"passwordAvailable":false,"passwordSet":false,"wifiAvailable":false}"#
    );

    let s = TestServer::start(&["-l", "127.0.0.1:0", "--allow-replug"]).await;
    // The response carries the state after the change.
    let (status, _, body) = send(s.addr(), Method::POST, "/kvm/usb/detach?timeout=1000", &[], None).await;
    assert_eq!((status, text(&body).as_str()), (StatusCode::OK, r#"{"attached":false,"absoluteMouse":true}"#));
    let (_, _, body) = s.get("/kvm/usb/state").await;
    assert_eq!(text(&body), r#"{"attached":false,"absoluteMouse":true}"#);

    let (status, _, _) = send(s.addr(), Method::POST, "/kvm/usb/attach?timeout=abc", &[], None).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let (status, _, _) = send(s.addr(), Method::POST, "/kvm/usb/attach?timeout=-1", &[], None).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);

    // timeout=0: no change.
    let (_, _, body) = send(s.addr(), Method::POST, "/kvm/usb/attach?timeout=0", &[], None).await;
    assert_eq!(text(&body), r#"{"attached":false,"absoluteMouse":true}"#);
    assert_eq!(s.usb.calls.lock().unwrap().as_slice(), ["disconnect"]);

    // Attaching is always allowed.
    let (_, _, body) = send(s.addr(), Method::POST, "/kvm/usb/attach", &[], None).await;
    assert_eq!(text(&body), r#"{"attached":true,"absoluteMouse":true}"#);
    assert_eq!(s.usb.calls.lock().unwrap().as_slice(), ["disconnect", "connect"]);
}

#[tokio::test]
async fn screenshot_and_streams() {
    let s = TestServer::start(&["-l", "127.0.0.1:0", "--jpeg-quality", "70", "--jpeg-subsampling", "444"]).await;

    let mut response = send_streaming(s.addr(), Method::GET, "/kvm/screen.mjpeg", &[("accept", "image/mjpeg+rects")], None).await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(header(response.headers(), "content-type"), "image/mjpeg+rects");
    assert_eq!(header(response.headers(), "x-jpeg-quality"), "70");
    assert_eq!(header(response.headers(), "x-jpeg-subsampling"), "444");
    let data = read_at_least(response.body_mut(), 12).await;
    assert_eq!(u16::from_le_bytes([data[0], data[1]]), 64);
    assert_eq!(u16::from_le_bytes([data[2], data[3]]), 48);
    assert_eq!(&data[4..8], &[0, 0, 0, 0]);
    let len = u32::from_le_bytes(data[8..12].try_into().unwrap()) as usize;
    let data = [data.clone(), read_at_least(response.body_mut(), 12 + len - data.len()).await].concat();
    assert_eq!(&data[12..14], &[0xFF, 0xD8]);
    // A change produces the next packet.
    s.screen.fill(usbkvm::backend::Rect { x: 0, y: 0, width: 8, height: 8 }, 0xFFFF);
    let more = read_at_least(response.body_mut(), 12).await;
    assert_eq!(u16::from_le_bytes([more[0], more[1]]), 64);

    let (status, _, _) = send(s.addr(), Method::GET, "/kvm/screen.mjpeg?quality=x", &[("accept", "image/mjpeg+rects")], None).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn https_redirect_from_plain_listener() {
    let dir = temp_dir("redirect");
    let cert = dir.join("cert.pem");
    let key = dir.join("key.pem");
    let port = std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
    let tls = format!("127.0.0.1:{port},tls");
    let s = TestServer::start(&[
        "-l",
        "127.0.0.1:0",
        "-l",
        &tls,
        "--https-redirect",
        "--cert",
        cert.to_str().unwrap(),
        "--cert-key",
        key.to_str().unwrap(),
        "--auto-create-cert",
        "--allow-host",
        "usbkvm.local",
    ])
    .await;
    let reply = raw(s.addr(), "GET /kvm/viewer.html?a=1 HTTP/1.1\r\nHost: usbkvm.local:8080\r\n\r\n").await;
    assert!(reply.starts_with("HTTP/1.1 307"), "{reply}");
    assert!(reply.to_ascii_lowercase().contains(&format!("location: https://usbkvm.local:{port}/kvm/viewer.html?a=1\r\n")), "{reply}");
    // API calls are redirected too, before routing.
    let reply = raw(s.addr(), "POST /kvm/keyboard HTTP/1.1\r\nHost: usbkvm.local\r\nContent-Length: 0\r\n\r\n").await;
    assert!(reply.starts_with("HTTP/1.1 307"), "{reply}");
    let reply = raw(s.addr(), "OPTIONS * HTTP/1.1\r\nHost: usbkvm.local\r\n\r\n").await;
    assert!(reply.starts_with("HTTP/1.1 400"), "{reply}");
    std::fs::remove_dir_all(dir).unwrap();
}

#[tokio::test]
async fn cross_site_posts_are_refused() {
    let s = TestServer::start(&["-l", "127.0.0.1:0", "--allow-replug"]).await;
    s.hid.set_absolute_active(false);
    let pointer = |origin: &str| {
        let addr = s.addr();
        let origin = origin.to_owned();
        async move {
            let mut headers = vec![("content-type", "text/plain")];
            if !origin.is_empty() {
                headers.push(("origin", origin.as_str()));
            }
            send(addr, Method::POST, "/kvm/pointer", &headers, Some(br#"{"type":"BootMouse","events":[{"x":1,"y":1}]}"#)).await.0
        }
    };
    let other_port = format!("http://127.0.0.1:{}", s.addr().port() + 1);
    for origin in ["https://evil.example", "null", other_port.as_str()] {
        assert_eq!(pointer(origin).await, StatusCode::FORBIDDEN, "{origin}");
    }
    let (status, _, _) = send(s.addr(), Method::POST, "/kvm/usb/detach", &[("origin", "https://evil.example")], None).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert!(s.usb.calls.lock().unwrap().is_empty());
    assert!(s.hid.take(HidFunction::BootMouse).is_empty());

    // Same origin (case-insensitive) and no Origin pass; GET is not checked.
    assert_eq!(pointer(&format!("HTTP://{}", s.addr())).await, StatusCode::NO_CONTENT);
    assert_eq!(pointer("").await, StatusCode::NO_CONTENT);
    assert_eq!(s.hid.take(HidFunction::BootMouse).len(), 2);
    let (status, _, _) = send(s.addr(), Method::GET, "/kvm/usb/state", &[("origin", "https://evil.example")], None).await;
    assert_eq!(status, StatusCode::OK);
}

#[tokio::test]
async fn a_password_set_from_the_web_ui_guards_the_apis() {
    let dir = temp_dir("password");
    let file = dir.join("password");
    let s = TestServer::start(&["-l", "127.0.0.1:0", "--password-file", file.to_str().unwrap()]).await;
    let info = |s: &TestServer, auth: Option<&'static str>| {
        let addr = s.addr();
        async move {
            let headers: Vec<(&str, &str)> = auth.map(|a| ("authorization", a)).into_iter().collect();
            send(addr, Method::GET, "/kvm/info", &headers, None).await
        }
    };
    let (status, _, body) = info(&s, None).await;
    assert_eq!(status, StatusCode::OK);
    assert!(text(&body).ends_with(r#""passwordAvailable":true,"passwordSet":false,"wifiAvailable":false}"#), "{}", text(&body));

    let (status, _, body) = s.post_json("/kvm/password", r#"{"password":"1234567"}"#).await;
    assert_eq!((status, text(&body).as_str()), (StatusCode::BAD_REQUEST, "The password needs 8 to 128 characters"));
    let (status, headers, body) = s.post_json("/kvm/password", r#"{"password":"secreto1"}"#).await;
    assert_eq!(status, StatusCode::OK);
    assert!(text(&body).contains(r#""passwordSet":true"#));
    // The browser that set it keeps going with a session.
    let cookie = header(&headers, "set-cookie");
    assert!(cookie.starts_with("usbkvm_session=") && cookie.contains("HttpOnly") && cookie.contains("SameSite=Strict"), "{cookie}");
    let session = cookie.split(';').next().unwrap().to_owned();
    assert_eq!(send(s.addr(), Method::GET, "/kvm/info", &[("cookie", &session)], None).await.0, StatusCode::OK);

    // The APIs ask for it now; any user name works. The web UI's files do not, so the lock
    // screen can show.
    for path in ["/kvm/info", "/api/agent/v1/info"] {
        let (status, headers, _) = s.get(path).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{path}");
        assert_eq!(header(&headers, "www-authenticate"), r#"Basic realm="UsbKVM", charset="UTF-8""#);
    }
    assert_ne!(s.get("/kvm/viewer.html").await.0, StatusCode::UNAUTHORIZED);
    // The web UI gets no challenge, which would open the browser's own password prompt.
    let (status, headers, _) = send(s.addr(), Method::GET, "/kvm/info", &[("usbkvm-web", "1")], None).await;
    assert_eq!((status, headers.contains_key("www-authenticate")), (StatusCode::UNAUTHORIZED, false));
    assert_eq!(info(&s, Some("Basic eDpvdHJh")).await.0, StatusCode::UNAUTHORIZED);
    assert_eq!(info(&s, Some("Basic eDpzZWNyZXRvMQ==")).await.0, StatusCode::OK);

    // The lock screen: a wrong password gets 403, the right one a session, the lock button
    // ends it.
    let login = |password: &'static str| {
        let addr = s.addr();
        async move {
            let body = format!(r#"{{"password":"{password}"}}"#);
            send(addr, Method::POST, "/kvm/login", &[("content-type", "application/json")], Some(body.as_bytes())).await
        }
    };
    let (status, _, body) = login("otra").await;
    assert_eq!((status, text(&body).as_str()), (StatusCode::FORBIDDEN, "Wrong password"));
    let (status, headers, _) = login("secreto1").await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let session = header(&headers, "set-cookie").split(';').next().unwrap().to_owned();
    assert_eq!(send(s.addr(), Method::GET, "/kvm/info", &[("cookie", &session)], None).await.0, StatusCode::OK);
    let (status, headers, _) = send(s.addr(), Method::POST, "/kvm/logout", &[("cookie", &session)], None).await;
    assert!(status == StatusCode::NO_CONTENT && header(&headers, "set-cookie").contains("Max-Age=0"));
    assert_eq!(send(s.addr(), Method::GET, "/kvm/info", &[("cookie", &session)], None).await.0, StatusCode::UNAUTHORIZED);

    // Removing it needs it, and opens the server again.
    let (status, _, _) = s.post_json("/kvm/password", r#"{"password":null}"#).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    let (status, _, _) = send(
        s.addr(),
        Method::POST,
        "/kvm/password",
        &[("content-type", "application/json"), ("authorization", "Basic eDpzZWNyZXRvMQ==")],
        Some(br#"{"password":null}"#),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(!file.exists());
    assert_eq!(info(&s, None).await.0, StatusCode::OK);
    std::fs::remove_dir_all(dir).unwrap();

    // Without --password-file there is none to set.
    let s = TestServer::start(&["-l", "127.0.0.1:0"]).await;
    let (status, _, _) = s.post_json("/kvm/password", r#"{"password":"secreto1"}"#).await;
    assert_eq!(status, StatusCode::CONFLICT);
}

#[tokio::test]
async fn the_lock_button_and_a_new_password_end_open_screen_streams() {
    let dir = temp_dir("streams");
    let file = dir.join("password");
    let s = TestServer::start(&["-l", "127.0.0.1:0", "--password-file", file.to_str().unwrap()]).await;
    let ends = |mut response: http::Response<hyper::body::Incoming>| async move {
        use http_body_util::BodyExt;
        tokio::time::timeout(std::time::Duration::from_secs(5), async { while let Some(Ok(_)) = response.body_mut().frame().await {} }).await.is_ok()
    };
    let stream = |headers: Vec<(&'static str, String)>| {
        let addr = s.addr();
        async move {
            let mut headers: Vec<(&str, &str)> = headers.iter().map(|(k, v)| (*k, v.as_str())).collect();
            headers.push(("accept", "image/mjpeg+rects"));
            let mut response = send_streaming(addr, Method::GET, "/kvm/screen.mjpeg", &headers, None).await;
            assert_eq!(response.status(), StatusCode::OK);
            read_at_least(response.body_mut(), 12).await;
            response
        }
    };

    // Watched with no password: setting one ends it.
    let open = stream(vec![]).await;
    let (status, headers, _) = s.post_json("/kvm/password", r#"{"password":"secreto1"}"#).await;
    assert_eq!(status, StatusCode::OK);
    assert!(ends(open).await, "a password was set");

    // The lock button ends the stream of its session, not one sent with HTTP Basic.
    let session = header(&headers, "set-cookie").split(';').next().unwrap().to_owned();
    let watched = stream(vec![("cookie", session.clone())]).await;
    let mut agent = stream(vec![("authorization", "Basic eDpzZWNyZXRvMQ==".into())]).await;
    let (status, _, _) = send(s.addr(), Method::POST, "/kvm/logout", &[("cookie", &session)], None).await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    assert!(ends(watched).await, "the lock button");
    tokio::time::sleep(std::time::Duration::from_millis(1500)).await;
    s.screen.fill(usbkvm::backend::Rect { x: 0, y: 0, width: 8, height: 8 }, 0xFFFF);
    assert!(read_at_least(agent.body_mut(), 12).await.len() >= 12, "HTTP Basic still holds");

    // A new password ends it too.
    let (status, _, _) = send(
        s.addr(),
        Method::POST,
        "/kvm/password",
        &[("content-type", "application/json"), ("authorization", "Basic eDpzZWNyZXRvMQ==")],
        Some(br#"{"password":"secreto2"}"#),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(ends(agent).await, "a new password");
    std::fs::remove_dir_all(dir).unwrap();
}

/// A stand-in for nmcli: keeps its connections in files next to it and logs its calls.
#[cfg(unix)]
const FAKE_NMCLI: &str = r#"#!/bin/sh
d=$(dirname "$0")
echo "$*" >> "$d/calls"
case "$*" in
"-t -f NAME,UUID,TYPE,STATE connection show") cat "$d/list" ;;
"-t -f connection.uuid,802-11-wireless.ssid connection show uuid "*) shift 5
  while [ $# -gt 0 ]; do echo "connection.uuid:$2"; echo "802-11-wireless.ssid:$(grep "^$2 " "$d/ssids" | cut -d' ' -f2-)"; echo; shift 2; done ;;
"connection add "*) n=$(wc -l < "$d/list" | tr -d ' '); echo "$6:u$n:802-11-wireless:" >> "$d/list"; echo "u$n $6" >> "$d/ssids" ;;
"connection delete uuid "*) grep -v ":$4:" "$d/list" > "$d/l2"; mv "$d/l2" "$d/list" ;;
*) echo "unexpected: $*" >&2; exit 2 ;;
esac
"#;

#[cfg(unix)]
#[tokio::test]
async fn wifi_networks_are_added_and_removed_but_not_the_last_link() {
    use std::os::unix::fs::PermissionsExt;
    let dir = temp_dir("nmcli");
    let nmcli = dir.join("nmcli");
    std::fs::write(&nmcli, FAKE_NMCLI).unwrap();
    std::fs::set_permissions(&nmcli, std::fs::Permissions::from_mode(0o755)).unwrap();
    std::fs::write(dir.join("list"), "Wired:u0:802-3-ethernet:\nUpstairs:u1:802-11-wireless:activated\nusbkvm-setup:u9:802-11-wireless:\n").unwrap();
    std::fs::write(dir.join("ssids"), "u1 Upstairs:5G\n").unwrap();
    let s = TestServer::start(&["-l", "127.0.0.1:0", "--nmcli", nmcli.to_str().unwrap()]).await;

    let (status, _, body) = s.get("/kvm/wifi").await;
    assert_eq!((status, text(&body).as_str()), (StatusCode::OK, r#"{"networks":[{"id":"u1","ssid":"Upstairs:5G","connected":true}],"accessPoint":false}"#));

    let (status, _, _) = s.post_json("/kvm/wifi/add", r#"{"ssid":"Home","password":"1234567"}"#).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let (status, _, body) = s.post_json("/kvm/wifi/add", r#"{"ssid":"Home","password":"12345678"}"#).await;
    assert_eq!(
        (status, text(&body).as_str()),
        (StatusCode::OK, r#"{"networks":[{"id":"u1","ssid":"Upstairs:5G","connected":true},{"id":"u3","ssid":"Home","connected":false}],"accessPoint":false}"#)
    );
    let calls = std::fs::read_to_string(dir.join("calls")).unwrap();
    assert!(
        calls.contains("connection add type wifi con-name Home ssid Home connection.autoconnect yes wifi-sec.key-mgmt wpa-psk wifi-sec.psk 12345678\n"),
        "{calls}"
    );
    // Two nmcli runs list them all, however many are saved.
    s.get("/kvm/wifi").await;
    let listed = std::fs::read_to_string(dir.join("calls")).unwrap()[calls.len()..].to_owned();
    assert_eq!(listed.lines().count(), 2, "{listed}");
    let (status, _, body) = s.post_json("/kvm/wifi/add", r#"{"ssid":"Home","password":"otherpass"}"#).await;
    assert_eq!((status, text(&body).as_str()), (StatusCode::CONFLICT, "'Home' is saved already; remove it first to change its password"));

    let (status, _, _) = s.post_json("/kvm/wifi/remove", r#"{"id":"nope"}"#).await;
    assert_eq!(status, StatusCode::CONFLICT);
    let (status, _, body) = s.post_json("/kvm/wifi/remove", r#"{"id":"u3"}"#).await;
    assert_eq!((status, text(&body).as_str()), (StatusCode::OK, r#"{"networks":[{"id":"u1","ssid":"Upstairs:5G","connected":true}],"accessPoint":false}"#));
    // The only saved network, connected, with no setup network: nothing would reach the Pi.
    let (status, _, _) = s.post_json("/kvm/wifi/remove", r#"{"id":"u1"}"#).await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert!(!std::fs::read_to_string(dir.join("calls")).unwrap().contains("delete uuid u1"));
    std::fs::remove_dir_all(dir).unwrap();

    let s = TestServer::start(&["-l", "127.0.0.1:0"]).await;
    let (status, _, _) = s.get("/kvm/wifi").await;
    assert_eq!(status, StatusCode::CONFLICT);
}

/// What phones and PCs fetch when they join a network, on the setup network: each must get the
/// setup page's address (a captive portal), never a 2xx that reads as "internet works" or a
/// 421 that reads as "no internet".
#[tokio::test]
async fn the_setup_network_answers_every_os_probe_with_the_setup_page() {
    use tower::ServiceExt;
    let s = TestServer::start(&["-l", "127.0.0.1:0", "--nmcli", "/nonexistent/nmcli", "--setup-ap", "UsbKVM"]).await;
    // `local`: the Pi's address the client connected to.
    let request = |local: &str, remote: &str, host: Option<&str>, path: &str| {
        let mut req = http::Request::builder().uri(path);
        if let Some(host) = host {
            req = req.header("host", host);
        }
        let mut req = req.body(axum::body::Body::empty()).unwrap();
        let (local, remote) = (Some(local.parse().unwrap()), Some(remote.parse().unwrap()));
        req.extensions_mut().insert(usbkvm::http::ConnInfo { tls: false, remote, local });
        usbkvm::http::router(s.app.clone()).oneshot(req)
    };
    let on_setup_network = |host, path| request("10.42.0.1:80", "10.42.0.23:50000", host, path);
    let probes = [
        (Some("captive.apple.com"), "/hotspot-detect.html"),
        (Some("connectivitycheck.gstatic.com"), "/generate_204"),
        (Some("clients3.google.com"), "/generate_204"),
        (Some("www.msftconnecttest.com"), "/connecttest.txt"),
        (Some("www.msftconnecttest.com"), "/redirect"),
        (Some("10.42.0.1"), "/"),
        (None, "/hotspot-detect.html"),
    ];
    for (host, path) in probes {
        let response = on_setup_network(host, path).await.unwrap();
        assert_eq!(response.status(), StatusCode::FOUND, "{host:?}{path}");
        assert_eq!(header(response.headers(), "location"), "http://10.42.0.1/kvm/viewer.html", "{host:?}{path}");
    }
    assert_eq!(on_setup_network(Some("10.42.0.1"), "/kvm/viewer.html").await.unwrap().status(), StatusCode::OK);
    // Off the setup network, an unknown name is still refused (DNS rebinding).
    let response = request("192.168.1.34:80", "192.168.1.50:50000", Some("connectivitycheck.gstatic.com"), "/generate_204").await.unwrap();
    assert_eq!(response.status(), StatusCode::MISDIRECTED_REQUEST);
}

#[tokio::test]
async fn a_keyboard_batch_finishes_when_the_browser_goes_away() {
    let s = TestServer::start(&["-l", "127.0.0.1:0"]).await;
    let addr = s.addr();
    // Shift down, then Shift+A and the releases 250 ms apart; the request is dropped after
    // the first report.
    let batch = tokio::spawn(async move {
        let body = br#"{"keys":[{"scanCode":225,"isDown":true},{"scanCode":4,"isDown":true,"delay":250},{"scanCode":4,"isDown":false,"delay":250},{"scanCode":225,"isDown":false,"delay":250}]}"#;
        send(addr, Method::POST, "/kvm/keyboard", &[("content-type", "application/json")], Some(body)).await
    });
    let mut reports = Vec::new();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while reports.is_empty() && std::time::Instant::now() < deadline {
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        reports.extend(s.hid.take(HidFunction::Keyboard));
    }
    if batch.is_finished() {
        let (status, _, body) = batch.await.unwrap();
        panic!("{status} {}", text(&body));
    }
    batch.abort();
    // The rest of the batch still runs: Shift+A, A up, Shift up.
    while reports.len() < 4 && std::time::Instant::now() < deadline {
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        reports.extend(s.hid.take(HidFunction::Keyboard));
    }
    assert_eq!(reports.first(), Some(&vec![0x02, 0, 0, 0, 0, 0, 0, 0]));
    assert_eq!(reports.last(), Some(&vec![0; 8]), "{reports:?}");
    assert_eq!(reports.len(), 4, "{reports:?}");
}

#[tokio::test]
async fn only_the_pis_own_names_are_served() {
    let s = TestServer::start(&["-l", "127.0.0.1:0", "--allow-host", "KVM.Example."]).await;
    let get = |host: &'static str| {
        let addr = s.addr();
        async move { raw(addr, &format!("GET /kvm/usb/state HTTP/1.1\r\nHost: {host}\r\n\r\n")).await }
    };
    // A rebound DNS name of another site: Origin would match Host, so the name itself is refused.
    for host in ["evil.example", "evil.example:80", "localhost.evil.example", "kvm.example.evil"] {
        let reply = get(host).await;
        assert!(reply.starts_with("HTTP/1.1 421"), "{host}: {reply}");
    }
    let rebound = raw(s.addr(), "POST /kvm/pointer HTTP/1.1\r\nHost: evil.example\r\nOrigin: http://evil.example\r\nContent-Type: text/plain\r\nContent-Length: 45\r\n\r\n{\"type\":\"bootmouse\",\"events\":[{\"x\":1,\"y\":1}]}").await;
    assert!(rebound.starts_with("HTTP/1.1 421"), "{rebound}");
    assert!(s.hid.take(HidFunction::BootMouse).is_empty());
    for host in ["127.0.0.1", "127.0.0.1:8080", "[::1]:80", "localhost", "LOCALHOST:80", "kvm.example", "kvm.example.:80"] {
        let reply = get(host).await;
        assert!(reply.starts_with("HTTP/1.1 200"), "{host}: {reply}");
    }
    let own = format!("{}.local", usbkvm::tls::host_name().to_ascii_lowercase());
    let reply = raw(s.addr(), &format!("GET /kvm/usb/state HTTP/1.1\r\nHost: {own}\r\n\r\n")).await;
    assert!(reply.starts_with("HTTP/1.1 200"), "{own}: {reply}");
}

#[tokio::test]
async fn no_page_can_frame_the_viewer() {
    let s = TestServer::start(&["-l", "127.0.0.1:0"]).await;
    for path in ["/kvm/viewer.html", "/kvm/usb/state", "/nothing"] {
        let (_, headers, _) = s.get(path).await;
        assert_eq!(header(&headers, "x-frame-options"), "DENY", "{path}");
        assert_eq!(header(&headers, "content-security-policy"), "frame-ancestors 'none'", "{path}");
        assert_eq!(header(&headers, "x-content-type-options"), "nosniff", "{path}");
    }
}

#[tokio::test]
async fn one_batch_holds_the_input_a_minute_at_most() {
    let s = TestServer::start(&["-l", "127.0.0.1:0"]).await;
    let keys = vec![r#"{"scanCode":4,"isDown":true,"delay":255}"#; 236].join(",");
    let (status, _, body) = s.post_json("/kvm/keyboard", &format!(r#"{{"keys":[{keys}]}}"#)).await;
    assert_eq!((status, text(&body).as_str()), (StatusCode::BAD_REQUEST, "The delays add up to more than 60000 ms"));
    let events = vec![r#"{"x":1,"y":1,"delay":255}"#; 236].join(",");
    let (status, _, body) = s.post_json("/kvm/pointer", &format!(r#"{{"type":"BootMouse","events":[{events}]}}"#)).await;
    assert_eq!((status, text(&body).as_str()), (StatusCode::BAD_REQUEST, "The delays add up to more than 60000 ms"));
    assert!(s.hid.take(HidFunction::Keyboard).is_empty());
}
