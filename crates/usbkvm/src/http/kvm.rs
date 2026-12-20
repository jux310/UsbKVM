//! The `/kvm/*` API the web UI uses: screen, input, USB and events.

use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::body::Body;
use axum::extract::Request;
use axum::response::Response;
use bytes::Bytes;
use futures_util::StreamExt;
use http::{StatusCode, header};
use serde::de::DeserializeOwned;

use super::{bad_request_text, json, parse_uint_integer, query_pairs, read_body, status};
use crate::api_types::*;
use crate::app::App;
use crate::auth::Grant;
use crate::hid::{KeyScan, PointerEvent, PointerResult, buttons};
use crate::logger;
use crate::settings::{EncoderSettings, JpegInput, Subsampling};

const INPUT_MAX_BYTES: usize = 64 * 1024;
const POLLING_TIMEOUT: Duration = Duration::from_secs(30);
/// The `delay`s of one keyboard or pointer batch together, in ms (the agent API's limit for
/// a batch's waits): a batch holds the input, and other requests wait for it.
const MAX_BATCH_DELAY_MS: u32 = 60_000;

/// Quality, subsampling and input from the query (names case-insensitive).
fn parse_jpeg_params(uri: &http::Uri, defaults: EncoderSettings) -> Option<EncoderSettings> {
    let mut settings = defaults;
    for pair in query_pairs(uri) {
        if pair.name.eq_ignore_ascii_case("quality") {
            let q = parse_uint_integer(&pair.value).filter(|q| (1..=100).contains(q))?;
            settings.quality = q as u8;
        } else if pair.name.eq_ignore_ascii_case("subsampling") {
            settings.subsampling = Subsampling::parse(&pair.value)?;
        } else if pair.name.eq_ignore_ascii_case("input") {
            settings.input = JpegInput::parse(&pair.value)?;
        }
    }
    Some(settings)
}

pub async fn screen_mjpeg(app: Arc<App>, req: Request, grant: Grant) -> Response {
    let Some(settings) = parse_jpeg_params(req.uri(), app.config.default_encoder) else {
        return status(StatusCode::BAD_REQUEST);
    };
    let Some(stream) = app.video.subscribe_rects(settings) else {
        return text_response(StatusCode::SERVICE_UNAVAILABLE, "Too many different JPEG settings in use: pick the quality and subsampling another viewer uses");
    };
    // What the encoder uses (hardware requests share the default quality and subsampling).
    let used = settings.normalize();
    Response::builder()
        .header("X-Jpeg-Quality", used.quality.to_string())
        .header("X-Jpeg-Subsampling", used.subsampling.name())
        .header(header::CONTENT_TYPE, "image/mjpeg+rects")
        .body(Body::from_stream(while_allowed(&app, grant, stream).map(Ok::<Bytes, std::io::Error>)))
        .unwrap()
}

/// `POST /kvm/screen.webrtc`: answers the browser's SDP offer and keeps the response open
/// while the WebRTC session runs (see [`crate::webrtc`]); 404 without the hardware encoder so
/// the viewer falls back to JPEG.
pub async fn screen_webrtc(app: Arc<App>, req: Request, conn: super::ConnInfo, grant: Grant) -> Response {
    if !app.h264_available() {
        return status(StatusCode::NOT_FOUND);
    }
    let offer = match read_json::<WebRtcOffer>(req, 64 * 1024, |_| None).await {
        Ok(offer) => offer,
        Err(response) => return response,
    };
    let Some(local) = conn.local else {
        return text_response(StatusCode::INTERNAL_SERVER_ERROR, "Unknown local address");
    };
    let (answer, session) = match crate::webrtc::start(app.clone(), &offer.sdp, local).await {
        Ok(started) => started,
        Err(crate::webrtc::StartError::Busy) => return text_response(StatusCode::SERVICE_UNAVAILABLE, "Too many screen streams over WebRTC"),
        Err(crate::webrtc::StartError::Offer(message)) => return bad_request_text(&message),
        Err(crate::webrtc::StartError::Io(e)) => return internal_error(e),
    };
    let mut head = (answer.len() as u32).to_le_bytes().to_vec();
    head.extend_from_slice(answer.as_bytes());
    // The answer, then nothing until the session ends; dropping the stream ends the session.
    let body = futures_util::stream::once(std::future::ready(Bytes::from(head))).chain(
        futures_util::stream::once(async move {
            let _ = session.ended.await;
            drop(session._stop);
            Bytes::new()
        })
        .filter(|b| std::future::ready(!b.is_empty())),
    );
    Response::builder()
        .header(header::CONTENT_TYPE, "application/x-usbkvm-webrtc")
        .header(header::CACHE_CONTROL, "no-store")
        .body(Body::from_stream(while_allowed(&app, grant, body).map(Ok::<Bytes, std::io::Error>)))
        .unwrap()
}

/// How often a screen stream checks that what let it in still would.
const GRANT_CHECK: Duration = Duration::from_secs(1);

/// `stream` until the lock button, a new or removed password or an expired session takes
/// back what let it in; the viewer then asks again and gets the lock screen.
fn while_allowed<S: futures_util::Stream<Item = Bytes>>(app: &Arc<App>, grant: Grant, stream: S) -> impl futures_util::Stream<Item = Bytes> + use<S> {
    let app = Arc::downgrade(app);
    let revoked = async move {
        let mut tick = tokio::time::interval(GRANT_CHECK);
        loop {
            tick.tick().await;
            if !app.upgrade().is_some_and(|app| app.auth.still_allows(&grant)) {
                return;
            }
        }
    };
    stream.take_until(revoked)
}

/// Reads a JSON request body: body limits, JSON errors as text/plain 400, `null` as an
/// empty 400, then validation.
#[allow(clippy::result_large_err)]
async fn read_json<T: DeserializeOwned>(req: Request, max: usize, validate: impl FnOnce(&T) -> Option<String>) -> Result<T, Response> {
    let body = read_body(req, max).await?;
    let value: Option<T> = match serde_json::from_slice(&body) {
        Ok(v) => v,
        Err(e) => return Err(bad_request_text(&e.to_string())),
    };
    let Some(value) = value else {
        return Err(status(StatusCode::BAD_REQUEST));
    };
    if let Some(error) = validate(&value) {
        return Err(bad_request_text(&error));
    }
    Ok(value)
}

fn validate_keyboard(r: &KeyboardEventRequest) -> Option<String> {
    if r.keys.is_empty() {
        return Some("Keys cannot be empty".into());
    }
    for key in &r.keys {
        match key {
            None => return Some("Key cannot be null".into()),
            Some(k) if k.scan_code == 0 => return Some("Invalid scan code".into()),
            _ => {}
        }
    }
    batch_delay(r.keys.iter().flatten().map(|k| k.delay))
}

fn batch_delay(delays: impl Iterator<Item = Option<u8>>) -> Option<String> {
    let total: u32 = delays.map(|d| d.unwrap_or(0) as u32).sum();
    (total > MAX_BATCH_DELAY_MS).then(|| format!("The delays add up to more than {MAX_BATCH_DELAY_MS} ms"))
}

fn validate_pointer(r: &PointerEventRequest) -> Option<String> {
    if r.events.is_empty() {
        return Some("Events cannot be empty".into());
    }
    for event in &r.events {
        match event {
            None => return Some("Event cannot be null".into()),
            Some(e) if e.x.is_none() != e.y.is_none() => return Some("x and y must be given together".into()),
            _ => {}
        }
    }
    batch_delay(r.events.iter().flatten().map(|e| e.delay))
}

pub async fn keyboard(app: Arc<App>, req: Request) -> Response {
    let request = match read_json::<KeyboardEventRequest>(req, INPUT_MAX_BYTES, validate_keyboard).await {
        Ok(r) => r,
        Err(response) => return response,
    };
    let scans: Vec<KeyScan> = request.keys.iter().flatten().map(|k| KeyScan::with_delay(k.scan_code, k.is_down, k.delay.unwrap_or(0))).collect();
    // On its own task: a client that goes away mid-batch (with `delay`s) must not leave a
    // key pressed on the host.
    let reset = request.reset.unwrap_or(false);
    let sent = tokio::spawn(async move { app.hid.send_keyboard(&scans, reset).await }).await.unwrap_or(false);
    if sent { status(StatusCode::NO_CONTENT) } else { status(StatusCode::INTERNAL_SERVER_ERROR) }
}

pub async fn keyboard_leds(app: Arc<App>) -> Response {
    json(StatusCode::OK, &KeyboardLedsResponse::from_report(app.leds()))
}

pub async fn pointer(app: Arc<App>, req: Request) -> Response {
    let request = match read_json::<PointerEventRequest>(req, INPUT_MAX_BYTES, validate_pointer).await {
        Ok(r) => r,
        Err(response) => return response,
    };
    let state_buttons = |e: &PointerEventItem, state: bool| {
        (if e.left == Some(state) { buttons::LEFT } else { 0 })
            | (if e.middle == Some(state) { buttons::MIDDLE } else { 0 })
            | (if e.right == Some(state) { buttons::RIGHT } else { 0 })
    };
    let events: Vec<PointerEvent> = request
        .events
        .iter()
        .flatten()
        .map(|e| PointerEvent {
            down: state_buttons(e, true),
            up: state_buttons(e, false),
            position: e.x.zip(e.y),
            wheel: e.wheel.unwrap_or(0),
            delay: e.delay.unwrap_or(0),
        })
        .collect();
    let reset = request.reset.unwrap_or(false);
    let was_absolute = app.hid.absolute_mouse_active();
    // Only an explicit change of mouse type (`switch`, which the web UI's menu alone sends)
    // may switch the mouse function, and only with --allow-replug: a stale tab never re-plugs.
    let switch = request.switch.unwrap_or(false);
    let absolute = request.kind == PointerType::AbsoluteMouse;
    // On its own task, like the keyboard: a dropped request must not leave a button held.
    let task_app = app.clone();
    let result = tokio::spawn(async move {
        if absolute { task_app.hid.send_absolute_mouse(&events, reset, switch).await } else { task_app.hid.send_boot_mouse(&events, reset, switch).await }
    })
    .await
    .unwrap_or(PointerResult::Failed);
    if app.hid.absolute_mouse_active() != was_absolute {
        app.publish_usb_state();
    }
    match result {
        PointerResult::Sent => status(StatusCode::NO_CONTENT),
        PointerResult::Failed => status(StatusCode::INTERNAL_SERVER_ERROR),
        PointerResult::SwitchRefused => conflict_text(REPLUG_REFUSED),
    }
}

pub async fn events(app: Arc<App>, req: Request) -> Response {
    let mut queue_id = None;
    for pair in query_pairs(req.uri()) {
        if pair.name.eq_ignore_ascii_case("queueId") && !pair.value_empty {
            match uuid::Uuid::parse_str(pair.value.trim()) {
                Ok(id) => queue_id = Some(id),
                Err(_) => return status(StatusCode::BAD_REQUEST),
            }
        }
    }

    let (consumer, is_new) = app.events.get_or_create(queue_id);
    if is_new {
        return json(StatusCode::OK, &QueueCreatedResponse { queue_id: consumer.id.to_string() });
    }

    let mut events = consumer.drain();
    if events.is_empty() {
        match consumer.next(POLLING_TIMEOUT).await {
            Some(event) => events.push(event),
            None => return status(StatusCode::NO_CONTENT),
        }
    }
    json(StatusCode::OK, &events)
}

/// Why a mouse switch or a USB disconnect was refused.
const REPLUG_REFUSED: &str = "Refused: this re-plugs the USB device, and rapid re-plugs hung Windows in testing. Change the mouse type from the web UI's menu, with the server started with --allow-replug.";
const DETACH_REFUSED: &str =
    "Refused: disconnecting re-plugs the USB device, and rapid re-plugs hung Windows in testing. Start the server with --allow-replug to allow it.";

fn conflict_text(message: &str) -> Response {
    text_response(StatusCode::CONFLICT, message)
}

fn text_response(code: StatusCode, message: &str) -> Response {
    let mut response = bad_request_text(message);
    *response.status_mut() = code;
    response
}

/// `setup_network`: the request came over the Pi's setup network.
pub async fn info(app: Arc<App>, setup_network: bool) -> Response {
    json(
        StatusCode::OK,
        &KvmInfoResponse {
            keyboard_layout: app.keyboard_layout.id.clone(),
            replug_allowed: app.config.allow_replug,
            agents: app.agents_state(),
            password_available: app.auth.available(),
            password_set: app.auth.enabled(),
            wifi_available: app.wifi.is_some(),
            setup_network,
        },
    )
}

pub const SESSION_COOKIE: &str = "usbkvm_session";

/// Sets the session cookie (`token`), or clears it with `None`. `Secure` over TLS only: the
/// web UI is served over plain HTTP too.
fn with_session(mut response: Response, token: Option<&str>, tls: bool) -> Response {
    let max_age = if token.is_some() { crate::auth::SESSION_LIFETIME.as_secs() } else { 0 };
    let cookie = format!("{SESSION_COOKIE}={}; Path=/; Max-Age={max_age}; HttpOnly; SameSite=Strict{}", token.unwrap_or(""), if tls { "; Secure" } else { "" });
    if let Ok(value) = http::HeaderValue::from_str(&cookie) {
        response.headers_mut().append(header::SET_COOKIE, value);
    }
    response
}

/// The lock screen: 204 with a session cookie for the right password, 403 otherwise (wrong
/// guesses from one address slow down, as with HTTP Basic).
pub async fn login(app: Arc<App>, req: Request, conn: super::ConnInfo) -> Response {
    let request = match read_json::<LoginRequest>(req, INPUT_MAX_BYTES, |r| {
        (r.password.chars().count() > crate::auth::MAX_LENGTH).then(|| "The password is too long".to_owned())
    })
    .await
    {
        Ok(r) => r,
        Err(response) => return response,
    };
    match app.auth.login(&request.password, conn.remote.map(|a| a.ip().to_canonical())).await {
        Ok(token) => with_session(status(StatusCode::NO_CONTENT), token.as_deref(), conn.tls),
        Err(_) => text_response(StatusCode::FORBIDDEN, "Wrong password"),
    }
}

/// Ends this browser's session (the lock button).
pub async fn logout(app: Arc<App>, req: Request, conn: super::ConnInfo) -> Response {
    if let Some(token) = super::session_token(&req) {
        app.auth.end_session(&token);
    }
    with_session(status(StatusCode::NO_CONTENT), None, conn.tls)
}

/// Sets or removes the password (the request passed the old one, if any). 409 without
/// `--password-file`. A new password ends every session but gets this browser a new one.
pub async fn password(app: Arc<App>, req: Request, conn: super::ConnInfo) -> Response {
    if !app.auth.available() {
        return conflict_text("No password can be set: start the server with --password-file");
    }
    let request =
        match read_json::<PasswordRequest>(req, INPUT_MAX_BYTES, |r| r.password.as_deref().filter(|p| !p.is_empty()).and_then(crate::auth::validate)).await {
            Ok(r) => r,
            Err(response) => return response,
        };
    match app.auth.set(request.password.filter(|p| !p.is_empty())).await {
        Ok(()) => {
            let session = app.auth.new_session();
            let response = info(app, false).await;
            if session.is_some() { with_session(response, session.as_deref(), conn.tls) } else { response }
        }
        Err(e) => internal_error(e),
    }
}

fn wifi_response(wifi: &crate::wifi::Wifi, result: Result<Vec<WifiNetwork>, crate::wifi::WifiError>) -> Response {
    use crate::wifi::WifiError;
    match result {
        Ok(networks) => json(StatusCode::OK, &wifi.response(networks)),
        Err(WifiError::Refused(message)) => conflict_text(&message),
        Err(WifiError::Failed(message)) => {
            logger::error(&format!("Wi-Fi: {message}"));
            text_response(StatusCode::BAD_GATEWAY, &message)
        }
    }
}

const WIFI_OFF: &str = "Wi-Fi networks cannot be changed: start the server with --nmcli";

pub async fn wifi_list(app: Arc<App>) -> Response {
    let Some(wifi) = &app.wifi else { return conflict_text(WIFI_OFF) };
    wifi_response(wifi, wifi.networks().await)
}

pub async fn wifi_scan(app: Arc<App>) -> Response {
    let Some(wifi) = &app.wifi else { return conflict_text(WIFI_OFF) };
    match wifi.scan().await {
        Ok(networks) => json(StatusCode::OK, &WifiScanResponse { networks }),
        Err(e) => text_response(StatusCode::BAD_GATEWAY, &e.to_string()),
    }
}

/// `from_setup`: the request came over the setup network.
pub async fn wifi_add(app: Arc<App>, req: Request, from_setup: bool) -> Response {
    let Some(wifi) = &app.wifi else { return conflict_text(WIFI_OFF) };
    let request = match read_json::<WifiAddRequest>(req, INPUT_MAX_BYTES, |r| crate::wifi::validate(&r.ssid, &r.password)).await {
        Ok(r) => r,
        Err(response) => return response,
    };
    wifi_response(wifi, wifi.add(&request.ssid, &request.password, from_setup).await)
}

pub async fn wifi_remove(app: Arc<App>, req: Request) -> Response {
    let Some(wifi) = &app.wifi else { return conflict_text(WIFI_OFF) };
    let request = match read_json::<WifiRemoveRequest>(req, INPUT_MAX_BYTES, |_| None).await {
        Ok(r) => r,
        Err(response) => return response,
    };
    wifi_response(wifi, wifi.remove(&request.id).await)
}

pub async fn agents_pause(app: Arc<App>, req: Request) -> Response {
    let request = match read_json::<AgentsPauseRequest>(req, INPUT_MAX_BYTES, |_| None).await {
        Ok(r) => r,
        Err(response) => return response,
    };
    app.update_agents_state(|s| s.paused = request.paused);
    json(StatusCode::OK, &app.agents_state())
}

fn internal_error(e: std::io::Error) -> Response {
    logger::error(&e.to_string());
    status(StatusCode::INTERNAL_SERVER_ERROR)
}

pub async fn usb_state(app: Arc<App>) -> Response {
    match app.usb.udc_state() {
        Ok(state) => json(StatusCode::OK, &app.usb_state_response(state.is_attached())),
        Err(e) => internal_error(e),
    }
}

/// Binds the UDC or soft-(dis)connects, then waits (`timeout` ms, 10 s by default) for the
/// new state, and answers with the state then. Disconnecting needs `--allow-replug` (409
/// otherwise).
pub async fn usb_attach(app: Arc<App>, req: Request, attach: bool) -> Response {
    let mut timeout = Duration::from_secs(10);
    for pair in query_pairs(req.uri()) {
        if pair.name.eq_ignore_ascii_case("timeout") {
            match parse_uint_integer(&pair.value) {
                Some(ms) => timeout = Duration::from_millis(ms as u64),
                None => return status(StatusCode::BAD_REQUEST),
            }
        }
    }

    let state = match app.usb.udc_state() {
        Ok(s) => s,
        Err(e) => return internal_error(e),
    };
    if !attach && state.is_attached() && !timeout.is_zero() && !app.config.allow_replug {
        return conflict_text(DETACH_REFUSED);
    }
    let mut state = state;
    if state.is_attached() != attach && !timeout.is_zero() {
        let unbound = match attach && state == crate::backend::UdcState::NotAttached {
            true => match app.usb.gadget_bound() {
                Ok(bound) => !bound,
                Err(e) => return internal_error(e),
            },
            false => false,
        };
        let result = if unbound {
            logger::debug(|| "Setting UDC".to_owned());
            app.usb.bind()
        } else {
            logger::debug(|| if attach { "Attaching USB" } else { "Detaching USB" }.to_owned());
            app.usb.soft_connect(attach)
        };
        if let Err(e) = result {
            return internal_error(e);
        }

        // Polls the UDC state every 50 ms.
        let start = Instant::now();
        loop {
            match app.usb.udc_state() {
                Ok(s) if s.is_attached() == attach => break,
                Ok(_) => {}
                Err(e) => return internal_error(e),
            }
            if start.elapsed() >= timeout {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        state = match app.usb.udc_state() {
            Ok(s) => s,
            Err(e) => return internal_error(e),
        };
    }

    json(StatusCode::OK, &app.usb_state_response(state.is_attached()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn jpeg_params() {
        let d = EncoderSettings::default();
        let p = |q: &str| parse_jpeg_params(&format!("/x?{q}").parse().unwrap(), d);
        assert_eq!(p("Quality=50&SUBSAMPLING=444&input=RGBX").unwrap().quality, 50);
        assert!(p("quality=0").is_none());
        assert!(p("quality=101").is_none());
        assert!(p("subsampling=411").is_none());
        assert!(p("input=x").is_none());
        assert_eq!(p("other=1").unwrap(), d);
    }
}
