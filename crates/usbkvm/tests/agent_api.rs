//! The `/api/agent/v1` contract: routes, validation errors, limits and response bodies.

mod common;

use base64::Engine as _;
use common::*;
use http::{Method, StatusCode};
use serde_json::Value;
use tokio::sync::oneshot;
use usbkvm::backend::HidFunction;
use usbkvm::hid::KeyScan;

fn json(b: &bytes::Bytes) -> Value {
    serde_json::from_slice(b).unwrap_or_else(|e| panic!("{e}: {}", text(b)))
}

#[tokio::test]
async fn info() {
    let s = TestServer::start(&["-l", "127.0.0.1:0"]).await;
    s.hooks.keyboard_leds(0b110);
    let (status, headers, body) = s.get("/api/agent/v1/info").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(header(&headers, "cache-control"), "no-store");
    assert_eq!(header(&headers, "content-type"), "application/json; charset=utf-8");
    let seq = s.screen_seq();
    let mut v = json(&body);
    assert!(v["last_change_ms"].as_u64().is_some(), "{v}");
    v.as_object_mut().unwrap().remove("last_change_ms");
    assert_eq!(v.as_object_mut().unwrap().remove("instance").unwrap().as_str().unwrap().len(), 12);
    assert_eq!(
        v.to_string(),
        format!(
            r#"{{"absolute_mouse":true,"api":"v1","display_enabled":true,"held":[],"keyboard_layout":"kbdus","keyboard_leds":{{"caps_lock":true,"num_lock":false,"scroll_lock":true}},"limits":{{"max_actions":100,"max_text_length":2000,"max_timeout_ms":30000,"max_wait_ms":10000}},"paused":false,"screen":{{"height":48,"width":64}},"seq":{seq},"usb":{{"attached":true,"state":"configured"}}}}"#
        )
    );
    assert!(text(&body).contains(r#""keyboard_leds":{"num_lock":false,"caps_lock":true,"scroll_lock":true},"keyboard_layout":"kbdus","instance":"#));
    s.usb.set_state(usbkvm::backend::UdcState::NotAttached);
    let (_, _, body) = s.get("/api/agent/v1/info").await;
    assert_eq!(json(&body)["usb"], serde_json::json!({"state": "notattached", "attached": false}));
}

trait Seq {
    fn screen_seq(&self) -> u32;
}

impl Seq for TestServer {
    fn screen_seq(&self) -> u32 {
        use usbkvm::backend::Screen;
        self.screen.seq()
    }
}

#[tokio::test]
async fn screenshot() {
    let s = TestServer::start(&["-l", "127.0.0.1:0"]).await;

    let (status, headers, body) = s.get("/api/agent/v1/screenshot?format=png&max_width=32&region=0,0,64,40").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(header(&headers, "content-type"), "image/png");
    assert_eq!(header(&headers, "cache-control"), "no-store");
    assert_eq!(header(&headers, "x-frame-seq"), s.screen_seq().to_string());
    assert_eq!(header(&headers, "x-scale"), "0.5");
    assert_eq!(header(&headers, "x-screen-size"), "64x48");
    assert_eq!(header(&headers, "x-region"), "0,0,64,40");
    assert_eq!(header(&headers, "x-image-size"), "32x20");
    assert_eq!(header(&headers, "x-display-enabled"), "1");
    let (_, _, info) = s.get("/api/agent/v1/info").await;
    assert_eq!(header(&headers, "x-instance"), json(&info)["instance"].as_str().unwrap());
    assert!(header(&headers, "x-last-change-ms").parse::<u64>().is_ok());
    assert_eq!(&body[1..4], b"PNG");
    assert_eq!(u32::from_be_bytes(body[16..20].try_into().unwrap()), 32);
    assert_eq!(u32::from_be_bytes(body[20..24].try_into().unwrap()), 20);

    let (status, headers, body) = s.get("/api/agent/v1/screenshot").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(header(&headers, "content-type"), "image/jpeg");
    assert_eq!(header(&headers, "x-scale"), "1");
    assert_eq!(&body[..2], &[0xFF, 0xD8]);

    for (query, error) in [
        ("foo=1", "unknown parameter \"foo\""),
        ("format=gif", "format must be \"jpeg\" or \"png\""),
        ("max_width=8", "max_width must be between 16 and 1920"),
        ("max_width=x", "max_width must be an integer"),
        ("quality=0", "quality must be between 1 and 100"),
        ("region=1,2,3", "region must be x,y,width,height"),
        ("region=0,0,0,1", "region is out of range"),
        ("region=60,0,10,10", "region 60,0,10,10 is outside the 64x48 screen"),
        ("Format=png", "unknown parameter \"Format\""),
    ] {
        let (status, headers, body) = s.get(&format!("/api/agent/v1/screenshot?{query}")).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{query}");
        assert_eq!(header(&headers, "cache-control"), "no-store");
        assert_eq!(json(&body), serde_json::json!({ "error": error }), "{query}");
    }
    let (_, _, body) = s.get("/api/agent/v1/screenshot?foo=1").await;
    assert_eq!(text(&body), r#"{"error":"unknown parameter \"foo\""}"#);
}

#[tokio::test]
async fn wait() {
    let s = TestServer::start(&["-l", "127.0.0.1:0"]).await;
    let seq = s.screen_seq();
    let (status, _, body) = s.get("/api/agent/v1/wait?timeout_ms=100&settle_ms=0").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(text(&body), format!(r#"{{"seq":{seq},"changed":false,"timed_out":true,"changed_rects":[],"screen":[64,48],"display_enabled":true}}"#));

    // A change after `since`, then quiet for settle_ms.
    let (_, _, body) = s.get(&format!("/api/agent/v1/wait?since={}&settle_ms=50&timeout_ms=2000", seq - 1)).await;
    let v = json(&body);
    assert_eq!((v["changed"].as_bool(), v["timed_out"].as_bool()), (Some(true), Some(false)));

    let addr = s.addr();
    let waiter = tokio::spawn(async move { send(addr, Method::GET, "/api/agent/v1/wait?settle_ms=50&timeout_ms=5000&region=0,0,16,16", &[], None).await });
    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    s.screen.fill(usbkvm::backend::Rect { x: 40, y: 40, width: 4, height: 4 }, 0xFFFF); // outside the region
    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    s.screen.fill(usbkvm::backend::Rect { x: 2, y: 2, width: 4, height: 4 }, 0xFFFF);
    let (_, _, body) = waiter.await.unwrap();
    let v = json(&body);
    assert_eq!((v["changed"].as_bool(), v["timed_out"].as_bool(), v["seq"].as_u64()), (Some(true), Some(false), Some(s.screen_seq() as u64)));
    // Both fills changed the screen after the wait started.
    assert_eq!(v["changed_rects"], serde_json::json!([[2, 2, 4, 4], [40, 40, 4, 4]]));

    for (query, error) in [
        ("since=-1", "since must be a frame sequence number"),
        ("since=1.5", "since must be a frame sequence number"),
        ("settle_ms=5001", "settle_ms must be between 0 and 5000"),
        ("timeout_ms=30001", "timeout_ms must be between 0 and 30000"),
        ("region=0,0,65,1", "region is outside the 64x48 screen"),
        ("x=1", "unknown parameter \"x\""),
    ] {
        let (status, _, body) = s.get(&format!("/api/agent/v1/wait?{query}")).await;
        assert_eq!((status, json(&body)), (StatusCode::BAD_REQUEST, serde_json::json!({ "error": error })), "{query}");
    }

    // A frame ahead of the current count is from before a daemon restart: said at once,
    // instead of "unchanged" after the whole timeout.
    let since = s.screen_seq() + 500;
    let (status, _, body) = s.get(&format!("/api/agent/v1/wait?since={since}&timeout_ms=30000")).await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(json(&body), serde_json::json!({"error": format!("frame {since} is from before the UsbKVM daemon restarted; take a new screenshot")}));

    // The screen as it is after the wait, and whether the host uses it.
    s.usb.set_display_enabled(false);
    s.screen.resize(32, 24);
    let (_, _, body) = s.get("/api/agent/v1/wait?timeout_ms=0").await;
    let v = json(&body);
    assert_eq!((&v["screen"], &v["display_enabled"]), (&serde_json::json!([32, 24]), &Value::Bool(false)));
}

async fn actions(s: &TestServer, body: &str) -> (StatusCode, Value) {
    let (status, headers, body) = s.post_json("/api/agent/v1/actions", body).await;
    assert_eq!(header(&headers, "cache-control"), "no-store", "{}", text(&body));
    (status, json(&body))
}

#[tokio::test]
async fn actions_validation() {
    let s = TestServer::start(&["-l", "127.0.0.1:0"]).await;

    let empty = raw(s.addr(), "POST /api/agent/v1/actions HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Length: 0\r\n\r\n").await;
    assert!(empty.starts_with("HTTP/1.1 400") && empty.contains("content-length: 0"), "{empty}");
    let big = raw(s.addr(), "POST /api/agent/v1/actions HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Length: 262145\r\n\r\n").await;
    assert!(big.starts_with("HTTP/1.1 413"), "{big}");

    let (status, v) = actions(&s, "{").await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(v["error"].as_str().unwrap().starts_with("invalid JSON: "));
    let (_, v) = actions(&s, r#"{"actions":[],"bogus":1}"#).await;
    assert!(v["error"].as_str().unwrap().starts_with("invalid JSON: "));
    let (_, v) = actions(&s, r#"{}"#).await;
    assert!(v["error"].as_str().unwrap().starts_with("invalid JSON: "));

    let many = format!(r#"{{"actions":[{}]}}"#, vec![r#"{"type":"wait","ms":0}"#; 101].join(","));
    for (body, expected) in [
        ("null", serde_json::json!({"error": "actions is required"})),
        (many.as_str(), serde_json::json!({"error": "too many actions (maximum 100)"})),
        (r#"{"actions":[],"scale":0.01}"#, serde_json::json!({"error": "scale must be between 0.01 and 16"})),
        (r#"{"actions":[],"scale":17}"#, serde_json::json!({"error": "scale must be between 0.01 and 16"})),
        (r#"{"actions":[],"origin":[1]}"#, serde_json::json!({"error": "origin must be [x, y]"})),
        (r#"{"actions":[{"type":"wait","ms":1},null]}"#, serde_json::json!({"error": "action cannot be null", "action_index": 1})),
        (r#"{"actions":[{"type":"jump"}]}"#, serde_json::json!({"error": "unknown action type \"jump\"", "action_index": 0})),
        (r#"{"actions":[{"type":"wait"}]}"#, serde_json::json!({"error": "wait requires ms", "action_index": 0})),
        (r#"{"actions":[{"type":"wait","ms":10001}]}"#, serde_json::json!({"error": "ms must be between 0 and 10000", "action_index": 0})),
        (r#"{"actions":[{"type":"key"}]}"#, serde_json::json!({"error": "key requires keys", "action_index": 0})),
        (r#"{"actions":[{"type":"key","keys":"ctrl+nope"}]}"#, serde_json::json!({"error": "unknown key \"nope\" in \"ctrl+nope\"", "action_index": 0})),
        (
            r#"{"actions":[{"type":"click","x":64,"y":0}]}"#,
            serde_json::json!({"error": "point (64, 0) is outside the 64x48 screen at scale 1", "action_index": 0}),
        ),
        (r#"{"actions":[{"type":"click","x":1}]}"#, serde_json::json!({"error": "x and y are required", "action_index": 0})),
        (
            r#"{"actions":[{"type":"click","button":"side"}]}"#,
            serde_json::json!({"error": "button must be \"left\", \"right\" or \"middle\"", "action_index": 0}),
        ),
        (r#"{"actions":[{"type":"right_click","button":"left"}]}"#, serde_json::json!({"error": "right_click does not take a button", "action_index": 0})),
        (r#"{"actions":[{"type":"drag","x":1,"y":1}]}"#, serde_json::json!({"error": "to_x and to_y are required", "action_index": 0})),
        (
            r#"{"actions":[{"type":"text","text":"ok"},{"type":"text","text":"né"}]}"#,
            serde_json::json!({"error": "the text has characters that the kbdus keyboard layout cannot type; nothing was sent", "action_index": 1, "untypeable": ["é"]}),
        ),
        (
            r#"{"actions":[{"type":"wait","ms":10000},{"type":"wait","ms":10000},{"type":"wait","ms":10000},{"type":"wait","ms":10000},{"type":"wait","ms":10000},{"type":"wait","ms":10000},{"type":"wait","ms":1}]}"#,
            serde_json::json!({"error": "the waits add up to more than 60000 ms"}),
        ),
        (r#"{"actions":[],"screenshot_after":{"settle_ms":-1}}"#, serde_json::json!({"error": "settle_ms must be between 0 and 5000"})),
        (r#"{"actions":[],"screenshot_after":{"region":[0,0,1]}}"#, serde_json::json!({"error": "region must be [x, y, width, height]"})),
        (r#"{"actions":[],"screenshot_after":{"format":"bmp"}}"#, serde_json::json!({"error": "format must be \"jpeg\" or \"png\""})),
        (
            r#"{"actions":[{"type":"key","keys":"a"}],"screenshot_after":{"region":[60,0,10,10]}}"#,
            serde_json::json!({"error": "region 60,0,10,10 is outside the 64x48 screen"}),
        ),
        (r#"{"actions":[],"screenshot_after":{"watch_region":[0,40,1,9]}}"#, serde_json::json!({"error": "region 0,40,1,9 is outside the 64x48 screen"})),
        (r#"{"actions":[],"screenshot_after":{"change_timeout_ms":30001}}"#, serde_json::json!({"error": "change_timeout_ms must be between 0 and 30000"})),
        (
            r#"{"actions":[{"type":"key","keys":"a","modifiers":"ctrl"}]}"#,
            serde_json::json!({"error": "modifiers only go with move, click, double_click, right_click, drag and scroll", "action_index": 0}),
        ),
        (
            r#"{"actions":[{"type":"click","x":1,"y":1,"modifiers":"ctrl+x"}]}"#,
            serde_json::json!({"error": "modifiers must be modifier keys (ctrl, shift, alt, win), not \"ctrl+x\"", "action_index": 0}),
        ),
        (r#"{"actions":[],"expect_unchanged":{"since":1,"region":[0,0,65,1]}}"#, serde_json::json!({"error": "region 0,0,65,1 is outside the 64x48 screen"})),
    ] {
        let (status, v) = actions(&s, body).await;
        assert_eq!((status, v), (StatusCode::BAD_REQUEST, expected), "{body}");
    }
    assert!(s.hid.take(HidFunction::Keyboard).is_empty());

    // Pointer actions need the absolute mouse to be the active function (409, nothing sent).
    s.hid.set_absolute_active(false);
    let (status, v) = actions(&s, r#"{"actions":[{"type":"key","keys":"a"},{"type":"move","x":1,"y":1}]}"#).await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(v, serde_json::json!({"error": "the absolute mouse is not the active pointer device; select it in the web UI first"}));
    assert!(s.hid.take(HidFunction::Keyboard).is_empty());
}

#[tokio::test]
async fn actions_run_with_screenshot_after() {
    let s = TestServer::start(&["-l", "127.0.0.1:0"]).await;

    let (status, v) = actions(
        &s,
        r#"{"actions":[{"type":"text","text":"Hié","skip_untypeable":true},{"type":"key","keys":"ctrl+a","hold_ms":0},{"type":"click","x":64,"y":48}],
            "scale":2,"origin":[0,0],
            "screenshot_after":{"format":"png","settle_ms":20,"timeout_ms":2000,"require_change":true,"max_width":32,"region":[0,0,64,48]}}"#,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{v}");
    assert_eq!(v["executed"], 3);
    assert_eq!(v["untypeable"], serde_json::json!(["é"]));
    let shot = &v["screenshot"];
    assert_eq!(shot["format"], "png");
    assert_eq!((shot["width"].as_i64(), shot["height"].as_i64()), (Some(32), Some(24)));
    assert_eq!(shot["scale"], serde_json::json!(0.5));
    assert_eq!(shot["region"], serde_json::json!([0, 0, 64, 48]));
    assert_eq!((shot["changed"].as_bool(), shot["timed_out"].as_bool()), (Some(true), Some(false)));
    let png = base64::engine::general_purpose::STANDARD.decode(shot["data"].as_str().unwrap()).unwrap();
    assert_eq!(&png[1..4], b"PNG");
    assert_eq!(v["seq"].as_u64(), Some(s.screen_seq() as u64));

    let keys = s.hid.take(HidFunction::Keyboard);
    // "H" with shift, "i", then ctrl+a down and up.
    assert_eq!(keys[0], vec![2, 0, 0, 0, 0, 0, 0, 0]);
    assert_eq!(keys[1], vec![2, 0, 0x0B, 0, 0, 0, 0, 0]);
    assert!(keys.contains(&vec![1, 0, 4, 0, 0, 0, 0, 0]));
    assert_eq!(keys.last().unwrap(), &vec![0; 8]);
    // Click at screenshot (64, 48) / scale 2 = screen (32, 24).
    let mouse = s.hid.take(HidFunction::AbsoluteMouse);
    assert_eq!(mouse[0], vec![1, 0, 0xFF, 0x40, 0x54, 0x41]);
    assert_eq!(mouse[1][1], 1);
    assert_eq!(mouse[2][1], 0);

    let (status, body_headers, body) = s.post_json("/api/agent/v1/actions", r#"{"actions":[],"screenshot_after":{"timeout_ms":0,"settle_ms":0}}"#).await;
    assert_eq!(status, StatusCode::OK);
    let _ = body_headers;
    assert!(text(&body).contains(r#""format":"jpeg","width":64,"height":48,"scale":1.0,"region":[0,0,64,48],"screen":[64,48],"#), "{}", text(&body));
    assert!(text(&body).starts_with(r#"{"executed":0,"seq_before":"#), "{}", text(&body));
}

#[tokio::test]
async fn actions_tell_when_the_host_does_not_use_the_display() {
    let s = TestServer::start(&["-l", "127.0.0.1:0"]).await;
    for enabled in [true, false] {
        s.usb.set_display_enabled(enabled);
        let (status, v) = actions(&s, r#"{"actions":[{"type":"key","keys":"a","hold_ms":0}]}"#).await;
        assert_eq!((status, &v["display_enabled"]), (StatusCode::OK, &Value::Bool(enabled)), "{v}");
    }
}

#[tokio::test]
async fn a_queued_batch_is_planned_when_its_turn_comes() {
    let s = TestServer::start(&["-l", "127.0.0.1:0"]).await;
    let addr = s.addr();
    // What another batch does while it runs.
    let running = s.app.agent_lock.clone().lock_owned().await;
    let holders = std::sync::Arc::strong_count(&s.app.agent_lock);
    let queue = |body: &'static str| {
        tokio::spawn(async move { send(addr, Method::POST, "/api/agent/v1/actions", &[("content-type", "application/json")], Some(body.as_bytes())).await })
    };
    let text = queue(r#"{"actions":[{"type":"text","text":"a"}]}"#);
    let click = queue(r#"{"actions":[{"type":"click","x":60,"y":40}]}"#);
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while std::sync::Arc::strong_count(&s.app.agent_lock) < holders + 2 {
        assert!(std::time::Instant::now() < deadline, "the batches never queued");
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    }
    // Meanwhile Caps Lock goes on and the host changes to a smaller mode.
    s.hooks.keyboard_leds(0b010);
    s.screen.resize(32, 24);
    drop(running);

    assert_eq!(text.await.unwrap().0, StatusCode::OK);
    assert_eq!(s.hid.take(HidFunction::Keyboard)[1], vec![0x02, 0, 0x04, 0, 0, 0, 0, 0], "a, with Caps Lock undone");
    let (status, _, body) = click.await.unwrap();
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(json(&body), serde_json::json!({"error": "point (60, 40) is outside the 32x24 screen at scale 1", "action_index": 0}));
}

#[tokio::test]
async fn actions_wait_for_a_late_change() {
    // Without require_change the screenshot waits up to change_timeout_ms for the host to
    // start painting, instead of returning the screen from before the input after settle_ms.
    let s = TestServer::start(&["-l", "127.0.0.1:0"]).await;
    let screen = s.screen.clone();
    let painter = tokio::spawn(async move {
        tokio::time::sleep(std::time::Duration::from_millis(400)).await;
        screen.fill(usbkvm::backend::Rect { x: 0, y: 0, width: 8, height: 8 }, 0x1234);
    });
    let start = std::time::Instant::now();
    let (status, v) = actions(&s, r#"{"actions":[{"type":"key","keys":"a","hold_ms":0}],"screenshot_after":{"settle_ms":50}}"#).await;
    painter.await.unwrap();
    assert_eq!(status, StatusCode::OK, "{v}");
    assert_eq!((v["changed"].as_bool(), v["screenshot"]["changed"].as_bool()), (Some(true), Some(true)), "{v}");
    assert_eq!(v["changed_rects"], serde_json::json!([[0, 0, 8, 8]]));
    assert!(start.elapsed() >= std::time::Duration::from_millis(400));

    // Nothing changes: settled unchanged after change_timeout_ms, not timed out; no image
    // with omit_unchanged.
    let start = std::time::Instant::now();
    let (_, v) = actions(&s, r#"{"actions":[],"screenshot_after":{"settle_ms":20,"change_timeout_ms":150,"omit_unchanged":true}}"#).await;
    let elapsed = start.elapsed();
    assert_eq!((v["changed"].as_bool(), v["timed_out"].as_bool()), (Some(false), Some(false)), "{v}");
    assert!(v.get("screenshot").is_none(), "{v}");
    assert_eq!(v["changed_rects"], serde_json::json!([]));
    assert!(elapsed >= std::time::Duration::from_millis(150) && elapsed < std::time::Duration::from_millis(2000), "{elapsed:?}");
}

#[tokio::test]
async fn actions_crop_to_changes_and_watch_region() {
    let s = TestServer::start_with_screen(&["-l", "127.0.0.1:0"], 640, 480).await;
    let screen = s.screen.clone();
    let painter = tokio::spawn(async move {
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        screen.fill(usbkvm::backend::Rect { x: 600, y: 0, width: 8, height: 8 }, 0x1111); // outside the watched region
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        screen.fill(usbkvm::backend::Rect { x: 100, y: 100, width: 20, height: 10 }, 0x2222);
    });
    let (status, v) = actions(
        &s,
        r#"{"actions":[],"screenshot_after":{"settle_ms":50,"require_change":true,"watch_region":[0,0,320,240],"crop_to_changes":true,"format":"png"}}"#,
    )
    .await;
    painter.await.unwrap();
    assert_eq!(status, StatusCode::OK, "{v}");
    // The crop covers the watched change, padded by 32 pixels; the other one does not widen it.
    assert_eq!(v["screenshot"]["region"], serde_json::json!([68, 68, 84, 74]), "{v}");
    assert_eq!(v["changed_rects"], serde_json::json!([[100, 100, 20, 10], [600, 0, 8, 8]]));
}

#[tokio::test]
async fn actions_that_switch_to_a_smaller_mode_return_the_new_screen() {
    let s = TestServer::start_with_screen(&["-l", "127.0.0.1:0"], 640, 480).await;
    let (app, screen) = (s.app.clone(), s.screen.clone());
    let host = tokio::spawn(async move {
        while !app.agents_state().active {
            tokio::time::sleep(std::time::Duration::from_millis(1)).await;
        }
        screen.resize(320, 240);
    });
    // The change is the whole new screen: its padding must not reach past it.
    let (status, v) = actions(&s, r#"{"actions":[],"screenshot_after":{"settle_ms":0,"timeout_ms":10000,"require_change":true,"crop_to_changes":true}}"#).await;
    host.await.unwrap();
    assert_eq!(status, StatusCode::OK, "{v}");
    assert_eq!((&v["screenshot"]["region"], &v["screenshot"]["screen"]), (&serde_json::json!([0, 0, 320, 240]), &serde_json::json!([320, 240])));
}

#[tokio::test]
async fn actions_refuse_keys_held_by_another_client() {
    let s = TestServer::start(&["-l", "127.0.0.1:0"]).await;
    // The web UI holds Ctrl (its Ctrl key toggle).
    let (status, _, _) = s.post_json("/kvm/keyboard", r#"{"keys":[{"scanCode":224,"isDown":true}]}"#).await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    s.hid.take(HidFunction::Keyboard);

    let (status, v) = actions(&s, r#"{"actions":[{"type":"text","text":"hi"}]}"#).await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(v, serde_json::json!({"error": "another client holds ctrl; release them in the web UI or send release_held: true", "held": ["ctrl"]}));
    assert!(s.hid.take(HidFunction::Keyboard).is_empty());
    let (_, _, body) = s.get("/api/agent/v1/info").await;
    assert_eq!(json(&body)["held"], serde_json::json!(["ctrl"]));

    // A held Win key is released after a Ctrl tap, so Windows does not open Start.
    let (status, _, _) = s.post_json("/kvm/keyboard", r#"{"keys":[{"scanCode":224,"isDown":false},{"scanCode":227,"isDown":true}]}"#).await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    s.hid.take(HidFunction::Keyboard);
    let (status, _) = actions(&s, r#"{"actions":[],"release_held":true}"#).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(s.hid.take(HidFunction::Keyboard), vec![vec![0x09, 0, 0, 0, 0, 0, 0, 0], vec![0x08, 0, 0, 0, 0, 0, 0, 0], vec![0; 8]]);
    let (status, _, _) = s.post_json("/kvm/keyboard", r#"{"keys":[{"scanCode":224,"isDown":true}]}"#).await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    s.hid.take(HidFunction::Keyboard);

    // With expect_unchanged the batch stops after the release: it may have changed the screen.
    let seq = s.screen_seq();
    let (status, v) = actions(&s, &format!(r#"{{"actions":[{{"type":"text","text":"h"}}],"release_held":true,"expect_unchanged":{{"since":{seq}}}}}"#)).await;
    assert_eq!(status, StatusCode::CONFLICT, "{v}");
    assert_eq!(s.hid.take(HidFunction::Keyboard), vec![vec![0; 8]]);
    let (status, _, _) = s.post_json("/kvm/keyboard", r#"{"keys":[{"scanCode":224,"isDown":true}]}"#).await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    s.hid.take(HidFunction::Keyboard);

    let (status, v) = actions(&s, r#"{"actions":[{"type":"text","text":"h"}],"release_held":true}"#).await;
    assert_eq!(status, StatusCode::OK, "{v}");
    let keys = s.hid.take(HidFunction::Keyboard);
    assert_eq!(keys[0], vec![0; 8]); // the reset first
    assert_eq!(keys[1], vec![0, 0, 0x0B, 0, 0, 0, 0, 0]);
}

#[tokio::test]
async fn actions_expect_unchanged_and_pause() {
    let s = TestServer::start(&["-l", "127.0.0.1:0"]).await;
    let seq = s.screen_seq();
    let (status, _) = actions(&s, &format!(r#"{{"actions":[{{"type":"key","keys":"a","hold_ms":0}}],"expect_unchanged":{{"since":{seq}}}}}"#)).await;
    assert_eq!(status, StatusCode::OK);
    s.hid.take(HidFunction::Keyboard);
    s.screen.fill(usbkvm::backend::Rect { x: 40, y: 40, width: 4, height: 4 }, 0x4444);
    // A change outside the region does not matter; inside it refuses the batch.
    let (status, _) =
        actions(&s, &format!(r#"{{"actions":[{{"type":"key","keys":"a","hold_ms":0}}],"expect_unchanged":{{"since":{seq},"region":[0,0,16,16]}}}}"#)).await;
    assert_eq!(status, StatusCode::OK);
    s.hid.take(HidFunction::Keyboard);
    let (status, v) = actions(&s, &format!(r#"{{"actions":[{{"type":"key","keys":"a"}}],"expect_unchanged":{{"since":{seq}}}}}"#)).await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(v["error"], format!("the screen changed after frame {seq}; take a new screenshot (nothing was sent)"));
    assert!(s.hid.take(HidFunction::Keyboard).is_empty());
    // A frame of another daemon instance is unknown: refused.
    let (status, v) =
        actions(&s, &format!(r#"{{"actions":[{{"type":"key","keys":"a"}}],"expect_unchanged":{{"since":{},"instance":"other"}}}}"#, s.screen_seq())).await;
    assert_eq!(status, StatusCode::CONFLICT, "{v}");
    assert!(s.hid.take(HidFunction::Keyboard).is_empty());
    // A frame from before a daemon restart (ahead of the current count) is unknown: refused.
    let (status, _) = actions(&s, &format!(r#"{{"actions":[{{"type":"key","keys":"a"}}],"expect_unchanged":{{"since":{}}}}}"#, s.screen_seq() + 500)).await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert!(s.hid.take(HidFunction::Keyboard).is_empty());

    // Paused from the web UI: 423, nothing sent.
    let (status, _, body) = s.post_json("/kvm/agents/pause", r#"{"paused":true}"#).await;
    assert_eq!((status, text(&body).as_str()), (StatusCode::OK, r#"{"paused":true,"active":false,"summary":"key a"}"#));
    let (status, v) = actions(&s, r#"{"actions":[{"type":"key","keys":"a"}]}"#).await;
    assert_eq!((status, v), (StatusCode::LOCKED, serde_json::json!({"error": "agents are paused from the web UI"})));
    assert!(s.hid.take(HidFunction::Keyboard).is_empty());
    let (_, _, body) = s.get("/kvm/info").await;
    assert_eq!(
        text(&body),
        r#"{"keyboardLayout":"kbdus","replugAllowed":false,"agents":{"paused":true,"active":false,"summary":"key a"},"passwordAvailable":false,"passwordSet":false,"wifiAvailable":false}"#
    );

    // A pause also stops the batch that is running.
    let (status, _, _) = s.post_json("/kvm/agents/pause", r#"{"paused":false}"#).await;
    assert_eq!(status, StatusCode::OK);
    let addr = s.addr();
    let batch = tokio::spawn(async move {
        send(
            addr,
            Method::POST,
            "/api/agent/v1/actions",
            &[("content-type", "application/json")],
            Some(br#"{"actions":[{"type":"wait","ms":300},{"type":"key","keys":"a"}]}"#),
        )
        .await
    });
    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    s.post_json("/kvm/agents/pause", r#"{"paused":true}"#).await;
    let (status, _, body) = batch.await.unwrap();
    assert_eq!(status, StatusCode::LOCKED);
    // The wait stops at once; the key never goes out.
    assert_eq!(json(&body), serde_json::json!({"error": "agents were paused from the web UI; the batch stopped", "action_index": 0, "executed": 0}));
    assert!(s.hid.take(HidFunction::Keyboard).iter().all(|r| r == &vec![0; 8]), "only the release");

    // It also stops a long wait and a long text in the middle.
    s.post_json("/kvm/agents/pause", r#"{"paused":false}"#).await;
    let batch = tokio::spawn(async move {
        send(addr, Method::POST, "/api/agent/v1/actions", &[("content-type", "application/json")], Some(br#"{"actions":[{"type":"wait","ms":5000}]}"#)).await
    });
    tokio::time::sleep(std::time::Duration::from_millis(150)).await;
    let start = std::time::Instant::now();
    s.post_json("/kvm/agents/pause", r#"{"paused":true}"#).await;
    let (status, _, _) = batch.await.unwrap();
    assert_eq!(status, StatusCode::LOCKED);
    assert!(start.elapsed() < std::time::Duration::from_secs(1));

    s.post_json("/kvm/agents/pause", r#"{"paused":false}"#).await;
    let text = "a".repeat(200);
    let body = format!(r#"{{"actions":[{{"type":"text","text":"{text}","delay_ms":5}}]}}"#);
    let batch =
        tokio::spawn(async move { send(addr, Method::POST, "/api/agent/v1/actions", &[("content-type", "application/json")], Some(body.as_bytes())).await });
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    s.post_json("/kvm/agents/pause", r#"{"paused":true}"#).await;
    let (status, _, body) = batch.await.unwrap();
    assert_eq!(status, StatusCode::LOCKED);
    assert_eq!(json(&body)["error"], "agents were paused from the web UI; the batch stopped during action 0, which ran in part");
    let presses = s.hid.take(HidFunction::Keyboard).iter().filter(|r| r[2] == 0x04).count();
    assert!(presses > 0 && presses < 200, "{presses}");
}

#[tokio::test]
async fn actions_type_with_the_host_layout() {
    let s = TestServer::start(&["-l", "127.0.0.1:0", "--keyboard-layout", "kbdusx"]).await;
    let (status, v) = actions(&s, r#"{"actions":[{"type":"text","text":"'é"}]}"#).await;
    assert_eq!(status, StatusCode::OK, "{v}");
    let keys = s.hid.take(HidFunction::Keyboard);
    // Dead quote, space, then AltGr+e.
    assert_eq!(
        keys,
        vec![
            vec![0, 0, 0x34, 0, 0, 0, 0, 0],
            vec![0; 8],
            vec![0, 0, 0x2C, 0, 0, 0, 0, 0],
            vec![0; 8],
            vec![0x40, 0, 0, 0, 0, 0, 0, 0],
            vec![0x40, 0, 0x08, 0, 0, 0, 0, 0],
            vec![0x40, 0, 0, 0, 0, 0, 0, 0],
            vec![0; 8],
        ]
    );
    let (_, _, body) = s.get("/api/agent/v1/info").await;
    assert_eq!(json(&body)["keyboard_layout"], "kbdusx");
}

#[tokio::test]
async fn actions_hid_failure_releases_keys() {
    let s = TestServer::start(&["-l", "127.0.0.1:0"]).await;
    s.hid.set_fail_writes(true);
    let (status, v) = actions(&s, r#"{"actions":[{"type":"wait","ms":1},{"type":"key","keys":"a"}]}"#).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(v, serde_json::json!({"error": "the HID device rejected the input (is the USB cable attached to the host?)", "action_index": 1, "executed": 1}));

    // Once the device works again, the next batch runs (the lock was released).
    s.hid.set_fail_writes(false);
    let (status, _) = actions(&s, r#"{"actions":[{"type":"key","keys":"b","hold_ms":0}]}"#).await;
    assert_eq!(status, StatusCode::OK);
}

/// The keyboard reports sent from now until `done` holds for them (or 5 s pass).
async fn wait_for_reports(s: &TestServer, done: impl Fn(&Vec<Vec<u8>>) -> bool) -> Vec<Vec<u8>> {
    let mut reports = Vec::new();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while !done(&reports) && std::time::Instant::now() < deadline {
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        reports.extend(s.hid.take(HidFunction::Keyboard));
    }
    reports
}

#[tokio::test]
async fn a_client_that_leaves_mid_batch_leaves_nothing_held() {
    let s = TestServer::start(&["-l", "127.0.0.1:0"]).await;
    let addr = s.addr();
    // Shift held for 3 s; the client goes away after 300 ms.
    let batch = tokio::spawn(async move {
        send(
            addr,
            Method::POST,
            "/api/agent/v1/actions",
            &[("content-type", "application/json")],
            Some(br#"{"actions":[{"type":"key","keys":"shift","hold_ms":3000}]}"#),
        )
        .await
    });
    let mut reports = wait_for_reports(&s, |r| !r.is_empty()).await;
    assert_eq!(reports, vec![vec![0x02, 0, 0, 0, 0, 0, 0, 0]]);
    assert!(!batch.is_finished());
    batch.abort();
    // Released (well before the 3 s hold ends), and the agent lock free for the next batch.
    let started = std::time::Instant::now();
    reports = wait_for_reports(&s, |r| r.last() == Some(&vec![0; 8])).await;
    assert_eq!(reports.last(), Some(&vec![0; 8]));
    assert!(started.elapsed() < std::time::Duration::from_secs(2));
    let (status, _) = actions(&s, r#"{"actions":[{"type":"key","keys":"a"}]}"#).await;
    assert_eq!(status, StatusCode::OK);
}

#[tokio::test]
async fn a_client_that_leaves_during_a_report_leaves_nothing_held() {
    let s = TestServer::start(&["-l", "127.0.0.1:0"]).await;
    let addr = s.addr();
    let (waits, go) = s.hid.hold_next_write();
    let batch = tokio::spawn(async move {
        let body = br#"{"actions":[{"type":"text","text":"a"}]}"#;
        send(addr, Method::POST, "/api/agent/v1/actions", &[("content-type", "application/json")], Some(body)).await
    });
    waits.await.unwrap();
    batch.abort();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
    while s.app.agents_state().active {
        assert!(std::time::Instant::now() < deadline, "the batch goes on without its client");
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    }
    // Only now does the host take the key press: the release must come after it.
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    drop(go);
    let _ended = tokio::time::timeout(std::time::Duration::from_secs(20), s.app.agent_lock.lock()).await.expect("the release never ends");
    assert_eq!(s.hid.take(HidFunction::Keyboard), vec![vec![0, 0, 4, 0, 0, 0, 0, 0], vec![0; 8]]);
}

/// Starts a batch whose client leaves while the report held back by `hold_next_write` waits for
/// the host, and returns once the server is done with it.
async fn leave_during_the_report(s: &TestServer, batch: tokio::task::JoinHandle<()>, (waits, go): (oneshot::Receiver<()>, oneshot::Sender<()>)) {
    waits.await.unwrap();
    batch.abort();
    // Time for the server to notice.
    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    drop(go);
    let _ended = tokio::time::timeout(std::time::Duration::from_secs(20), s.app.agent_lock.lock()).await.expect("the release never ends");
}

fn start_batch(s: &TestServer, body: &'static str) -> tokio::task::JoinHandle<()> {
    let addr = s.addr();
    tokio::spawn(async move {
        send(addr, Method::POST, "/api/agent/v1/actions", &[("content-type", "application/json")], Some(body.as_bytes())).await;
    })
}

#[tokio::test]
async fn a_client_that_leaves_during_the_release_after_a_pause_leaves_nothing_held() {
    let s = TestServer::start(&["-l", "127.0.0.1:0"]).await;
    let batch = start_batch(&s, r#"{"actions":[{"type":"key","keys":"alt","hold_ms":5000}]}"#);
    wait_for_reports(&s, |r| !r.is_empty()).await;
    // The release starts with a Ctrl tap, so that Alt alone does not open the menu bar.
    let held_back = s.hid.hold_next_write();
    s.app.update_agents_state(|a| a.paused = true);
    leave_during_the_report(&s, batch, held_back).await;
    assert!(s.app.hid.held().await.is_empty());
}

#[tokio::test]
async fn a_client_that_leaves_while_it_releases_what_another_holds_leaves_nothing_held() {
    let s = TestServer::start(&["-l", "127.0.0.1:0"]).await;
    // Alt, held in the web UI.
    assert!(s.app.hid.send_keyboard(&[KeyScan::new(0xE2, true)], false).await);
    let held_back = s.hid.hold_next_write();
    let batch = start_batch(&s, r#"{"actions":[{"type":"key","keys":"a"}],"release_held":true}"#);
    leave_during_the_report(&s, batch, held_back).await;
    assert!(s.app.hid.held().await.is_empty());
}
