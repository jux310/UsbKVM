//! H.264 screen stream over WebRTC, which works on a plain HTTP page.
//!
//! The browser posts its SDP offer (receive-only video) to `/kvm/screen.webrtc`; the response
//! starts with the answer (u32 little-endian length, then the SDP) and stays open while the
//! session runs, so it ends when the server ends the session and the session ends when this
//! request is aborted. The video plays in a hidden `<video>` and each new frame is drawn into
//! the screen canvas, which keeps the input handling, the scaling and the last image of the
//! JPEG stream. Picture loss and lost packets are handled by WebRTC itself (PLI, NACK).

use std::cell::{Cell, RefCell};
use std::rc::Rc;

use js_sys::{Array, Function, Object, Promise, Reflect};
use wasm_bindgen::JsCast;
use wasm_bindgen::prelude::*;
use wasm_bindgen_futures::JsFuture;
use web_sys::{AbortController, AbortSignal, CanvasRenderingContext2d, HtmlCanvasElement, HtmlElement};

use super::{BodyReader, Hooks, VideoError, u32_le};
use crate::dom::{Interval, Listener, call_method, document, error_message, ignore, listener, now};
use crate::http::{Req, check_ok, content_type, fetch, status_text};

pub const URL: &str = "/kvm/screen.webrtc";
pub const CONTENT_TYPE: &str = "application/x-usbkvm-webrtc";
/// No frame drawn for this long on a visible page ends the stream (milliseconds).
const STALL_MS: f64 = 5000.0;
const MAX_ANSWER: usize = 64 * 1024;

/// WebRTC is there and can decode H.264; otherwise why not.
pub fn unsupported_reason() -> Option<String> {
    let global = js_sys::global();
    if !Reflect::get(&global, &"RTCPeerConnection".into()).is_ok_and(|v| v.is_function()) {
        return Some("no WebRTC in this browser".into());
    }
    let h264 = Reflect::get(&global, &"RTCRtpReceiver".into())
        .and_then(|receiver| call_method(&receiver, "getCapabilities", &["video".into()]))
        .and_then(|caps| Reflect::get(&caps, &"codecs".into()))
        .map(|codecs| Array::from(&codecs).iter().any(|c| mime_type(&c).eq_ignore_ascii_case("video/H264")))
        // Without getCapabilities, let the offer find out.
        .unwrap_or(true);
    (!h264).then(|| "this browser cannot decode H.264".into())
}

fn mime_type(codec: &JsValue) -> String {
    Reflect::get(codec, &"mimeType".into()).ok().and_then(|m| m.as_string()).unwrap_or_default()
}

#[derive(Clone, Default)]
pub struct Stats {
    /// Frames drawn
    pub frames: u64,
    /// Bytes received (RTP payload and headers)
    pub bytes: u64,
    pub key_frames: u64,
    pub packets_lost: u64,
    /// Mean time frames waited in the jitter buffer over the last second, in ms
    pub jitter_buffer_ms: f64,
    /// Mean decode time over the last second, in ms
    pub decode_ms: f64,
    /// The browser's decoder ("ExternalDecoder", "libavcodec", ...)
    pub decoder: String,
}

pub struct Options<'a> {
    pub signal: &'a AbortSignal,
    pub hooks: &'a Hooks,
    /// Called about once a second
    pub on_stats: Rc<dyn Fn(&Stats)>,
}

/// Streams the screen over WebRTC into `canvas` until the session ends, fails or the signal
/// aborts, and returns how many frames it drew. Fails with [`VideoError::Unavailable`] when it
/// cannot work here (no WebRTC or H.264 in the browser, no encoder on the server).
pub async fn stream(canvas: &HtmlCanvasElement, options: Options<'_>) -> Result<u64, VideoError> {
    if let Some(reason) = unsupported_reason() {
        return Err(VideoError::Unavailable(reason));
    }
    let context: CanvasRenderingContext2d =
        canvas.get_context("2d").ok().flatten().and_then(|c| c.dyn_into().ok()).ok_or_else(|| VideoError::Other("Invalid canvas".into()))?;

    // Aborted with the caller's signal, or when the connection fails.
    let controller = AbortController::new().map_err(|e| VideoError::Other(error_message(&e)))?;
    let _outer = {
        let controller = controller.clone();
        listener(options.signal, "abort", Default::default(), move |_: web_sys::Event| controller.abort())
    };
    if options.signal.aborted() {
        controller.abort();
    }
    let signal = controller.signal();

    let session = Session::new(context, canvas.clone(), options.hooks)?;
    let failed = Rc::new(Cell::new(false));
    let _state = {
        let (pc, failed, controller) = (session.pc.clone(), failed.clone(), controller.clone());
        listener(session.pc.unchecked_ref(), "connectionstatechange", Default::default(), move |_: web_sys::Event| {
            let state = Reflect::get(&pc, &"connectionState".into()).ok().and_then(|s| s.as_string()).unwrap_or_default();
            if state == "failed" || state == "closed" {
                failed.set(true);
                controller.abort();
            }
        })
    };

    let offer = session.offer().await?;
    let body = serde_json::json!({ "sdp": offer }).to_string();
    let response = fetch(URL, Req { method: Some("POST"), json: Some(body), signal: Some(&signal), no_store: true, ..Default::default() })
        .await
        .map_err(VideoError::Unreachable)?;
    let status = response.status();
    if matches!(status, 404 | 405 | 501) {
        if let Some(body) = response.body() {
            ignore(&body.cancel());
        }
        return Err(VideoError::Unavailable(format!("The server offers no H.264 stream ({status})")));
    } else if let Err(e) = check_ok(&response).await {
        // A proxy answers these for a server that is away; the server itself gives a reason.
        let from_proxy = matches!(status, 502..=504) && e == status_text(&response);
        return Err(if from_proxy { VideoError::Unreachable(e) } else { VideoError::Other(e) });
    } else if content_type(&response) != CONTENT_TYPE {
        return Err(VideoError::Other("Received invalid content type from server".into()));
    }
    let mut reader = BodyReader::new(&response)?;
    let answer = async {
        let Some(head) = reader.read_exact(4).await? else { return Ok(None) };
        let length = u32_le(head, 0) as usize;
        if length > MAX_ANSWER {
            return Err("SDP answer too long".to_owned());
        }
        Ok(reader.read_exact(length).await?.map(|sdp| String::from_utf8_lossy(sdp).into_owned()))
    }
    .await?
    .ok_or_else(|| VideoError::Other("The server ended the stream before answering".into()))?;
    session.answer(&answer).await?;

    let _stats_timer = session.stats_timer(options.on_stats.clone());
    // The server sends a frame at least once a second (an unchanged one on a still screen):
    // none drawn for STALL_MS on a visible page means the decoder or the session hangs while
    // the connection stays up. End the stream; the viewer connects again. A hidden page
    // draws nothing (and may run no timers), so its time does not count: the wait starts
    // again whenever the page is shown.
    let stalled = Rc::new(Cell::new(false));
    let last = Rc::new(Cell::new((0u64, now())));
    let _shown = {
        let (state, last) = (session.state.clone(), last.clone());
        listener(&document(), "visibilitychange", Default::default(), move |_: web_sys::Event| last.set((state.borrow().stats.frames, now())))
    };
    let _watchdog = {
        let (state, stalled, controller) = (session.state.clone(), stalled.clone(), controller.clone());
        Interval::new(1000, move || {
            let frames = state.borrow().stats.frames;
            let now = now();
            if frames != last.get().0 || document().hidden() {
                last.set((frames, now));
            } else if frames > 0 && now - last.get().1 > STALL_MS {
                stalled.set(true);
                controller.abort();
            }
        })
    };

    // The response ends with the session.
    let result = reader.read_exact(1).await;
    let frames = session.state.borrow().stats.frames;
    match result {
        Ok(_) => Ok(frames),
        Err(_) if stalled.get() && !options.signal.aborted() => Err(VideoError::Other(format!("No video for {} s", STALL_MS / 1000.0))),
        Err(_) if failed.get() && !options.signal.aborted() => Err(VideoError::Other("The WebRTC connection failed".into())),
        Err(e) => Err(VideoError::Other(e)),
    }
}

/// The frame callback, dropped with the session.
type DrawSlot = Rc<RefCell<Option<Closure<dyn FnMut(JsValue, JsValue)>>>>;

struct State {
    context: CanvasRenderingContext2d,
    canvas: HtmlCanvasElement,
    on_first_frame: Rc<dyn Fn()>,
    on_resize: Rc<dyn Fn()>,
    stats: Stats,
    /// Totals of the last getStats, for the per-second means
    last: (f64, f64, f64, f64),
    /// requestVideoFrameCallback or requestAnimationFrame handle
    frame_request: i32,
}

/// The peer connection and the hidden video it plays into; closed on drop.
struct Session {
    pc: JsValue,
    video: HtmlElement,
    state: Rc<RefCell<State>>,
    _track: Listener,
    draw: DrawSlot,
    uses_video_frame_callback: bool,
}

impl Session {
    fn new(context: CanvasRenderingContext2d, canvas: HtmlCanvasElement, hooks: &Hooks) -> Result<Self, VideoError> {
        let class: Function =
            Reflect::get(&js_sys::global(), &"RTCPeerConnection".into()).and_then(|c| c.dyn_into()).map_err(|e| VideoError::Unavailable(error_message(&e)))?;
        let config = Object::new();
        set(&config, "bundlePolicy", &"max-bundle".into());
        let pc = Reflect::construct(&class, &Array::of1(&config)).map_err(|e| VideoError::Other(error_message(&e)))?;

        let init = Object::new();
        set(&init, "direction", &"recvonly".into());
        let transceiver = call_method(&pc, "addTransceiver", &["video".into(), init.into()]).map_err(|e| VideoError::Other(error_message(&e)))?;
        prefer_h264(&transceiver);

        // Hidden but rendered: browsers stop decoding for a video that is not.
        let video: HtmlElement = document().create_element("video").map_err(|e| VideoError::Other(error_message(&e)))?.unchecked_into();
        for attribute in ["muted", "autoplay", "playsinline"] {
            let _ = video.set_attribute(attribute, "");
        }
        set(&video, "muted", &true.into());
        let _ = video.set_attribute("aria-hidden", "true");
        video.style().set_css_text("position:fixed;left:0;top:0;width:2px;height:2px;opacity:0.01;pointer-events:none;z-index:-1");
        let _ = document().body().map(|b| b.append_child(&video));

        let state = Rc::new(RefCell::new(State {
            context,
            canvas,
            on_first_frame: hooks.on_first_frame.clone(),
            on_resize: hooks.on_resize.clone(),
            stats: Stats::default(),
            last: (0.0, 0.0, 0.0, 0.0),
            frame_request: 0,
        }));
        let uses_video_frame_callback = Reflect::get(&video, &"requestVideoFrameCallback".into()).is_ok_and(|f| f.is_function());
        let draw: DrawSlot = Rc::new(RefCell::new(None));
        {
            let (state, video_el, weak) = (state.clone(), video.clone(), Rc::downgrade(&draw));
            let last_time = Cell::new(-1.0);
            *draw.borrow_mut() = Some(Closure::new(move |_now: JsValue, metadata: JsValue| {
                let fresh = if uses_video_frame_callback {
                    true
                } else {
                    // requestAnimationFrame: draw when the video moved on.
                    let t = Reflect::get(&video_el, &"currentTime".into()).ok().and_then(|t| t.as_f64()).unwrap_or(0.0);
                    let fresh = t != last_time.get();
                    last_time.set(t);
                    fresh
                };
                if fresh {
                    draw_frame(&state, &video_el, &metadata);
                }
                if let Some(draw) = weak.upgrade() {
                    request_frame(&state, &video_el, &draw, uses_video_frame_callback);
                }
            }));
        }

        let track = {
            let (video, draw, state) = (video.clone(), draw.clone(), state.clone());
            listener(pc.unchecked_ref(), "track", Default::default(), move |event: web_sys::Event| {
                let receiver = Reflect::get(&event, &"receiver".into()).unwrap_or(JsValue::UNDEFINED);
                // Show frames as they come: no jitter buffer beyond what decoding needs.
                set(&receiver, "jitterBufferTarget", &0.into());
                set(&receiver, "playoutDelayHint", &0.into());
                let streams = Reflect::get(&event, &"streams".into()).map(|s| Array::from(&s)).unwrap_or_default();
                let stream = if streams.length() > 0 {
                    streams.get(0)
                } else {
                    let track = Reflect::get(&event, &"track".into()).unwrap_or(JsValue::UNDEFINED);
                    Reflect::get(&js_sys::global(), &"MediaStream".into())
                        .and_then(|c| c.dyn_into::<Function>())
                        .and_then(|c| Reflect::construct(&c, &Array::of1(&Array::of1(&track))))
                        .unwrap_or(JsValue::UNDEFINED)
                };
                set(&video, "srcObject", &stream);
                if let Ok(played) = call_method(&video, "play", &[])
                    && let Ok(promise) = played.dyn_into::<Promise>()
                {
                    ignore(&promise);
                }
                request_frame(&state, &video, &draw, uses_video_frame_callback);
            })
        };
        Ok(Self { pc, video, state, _track: track, draw, uses_video_frame_callback })
    }

    async fn offer(&self) -> Result<String, VideoError> {
        let offer = promise(call_method(&self.pc, "createOffer", &[])).await?;
        promise(call_method(&self.pc, "setLocalDescription", std::slice::from_ref(&offer))).await?;
        Reflect::get(&offer, &"sdp".into()).ok().and_then(|s| s.as_string()).ok_or_else(|| VideoError::Other("Empty SDP offer".into()))
    }

    async fn answer(&self, sdp: &str) -> Result<(), VideoError> {
        let answer = Object::new();
        set(&answer, "type", &"answer".into());
        set(&answer, "sdp", &sdp.into());
        promise(call_method(&self.pc, "setRemoteDescription", &[answer.into()])).await.map(|_| ())
    }

    /// Reads getStats about once a second and reports it.
    fn stats_timer(&self, on_stats: Rc<dyn Fn(&Stats)>) -> Interval {
        let (pc, state) = (self.pc.clone(), self.state.clone());
        Interval::new(1000, move || {
            let (pc, state, on_stats) = (pc.clone(), state.clone(), on_stats.clone());
            crate::dom::spawn(async move {
                let Ok(report) = promise(call_method(&pc, "getStats", &[])).await else { return };
                let Ok(values) = call_method(&report, "values", &[]) else { return };
                let Ok(Some(iter)) = js_sys::try_iter(&values) else { return };
                for entry in iter.flatten() {
                    let get = |key: &str| Reflect::get(&entry, &key.into()).ok();
                    let num = |key: &str| get(key).and_then(|v| v.as_f64()).unwrap_or(0.0);
                    if get("type").and_then(|t| t.as_string()).as_deref() != Some("inbound-rtp")
                        || get("kind").and_then(|k| k.as_string()).as_deref() != Some("video")
                    {
                        continue;
                    }
                    let stats = {
                        let mut s = state.borrow_mut();
                        let (delay, emitted, decode, decoded) =
                            (num("jitterBufferDelay"), num("jitterBufferEmittedCount"), num("totalDecodeTime"), num("framesDecoded"));
                        let (last_delay, last_emitted, last_decode, last_decoded) = s.last;
                        if emitted > last_emitted {
                            s.stats.jitter_buffer_ms = (delay - last_delay) / (emitted - last_emitted) * 1000.0;
                        }
                        if decoded > last_decoded {
                            s.stats.decode_ms = (decode - last_decode) / (decoded - last_decoded) * 1000.0;
                        }
                        s.last = (delay, emitted, decode, decoded);
                        s.stats.bytes = (num("bytesReceived") + num("headerBytesReceived")) as u64;
                        s.stats.key_frames = num("keyFramesDecoded") as u64;
                        s.stats.packets_lost = num("packetsLost").max(0.0) as u64;
                        s.stats.decoder = get("decoderImplementation").and_then(|d| d.as_string()).unwrap_or_default();
                        s.stats.clone()
                    };
                    on_stats(&stats);
                    break;
                }
            });
        })
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        let handle = self.state.borrow().frame_request;
        let cancel = if self.uses_video_frame_callback { "cancelVideoFrameCallback" } else { "cancelAnimationFrame" };
        let target: JsValue = if self.uses_video_frame_callback { self.video.clone().into() } else { js_sys::global().into() };
        let _ = call_method(&target, cancel, &[handle.into()]);
        self.draw.borrow_mut().take();
        let _ = call_method(&self.pc, "close", &[]);
        set(&self.video, "srcObject", &JsValue::NULL);
        self.video.remove();
    }
}

fn request_frame(state: &Rc<RefCell<State>>, video: &HtmlElement, draw: &DrawSlot, video_frame_callback: bool) {
    let draw = draw.borrow();
    let Some(callback) = draw.as_ref() else { return };
    let handle = if video_frame_callback {
        call_method(video, "requestVideoFrameCallback", &[callback.as_ref().clone()])
    } else {
        call_method(&js_sys::global(), "requestAnimationFrame", &[callback.as_ref().clone()])
    };
    if let Some(handle) = handle.ok().and_then(|h| h.as_f64()) {
        state.borrow_mut().frame_request = handle as i32;
    }
}

fn draw_frame(state: &Rc<RefCell<State>>, video: &HtmlElement, _metadata: &JsValue) {
    let dimension = |key: &str| Reflect::get(video, &key.into()).ok().and_then(|v| v.as_f64()).unwrap_or(0.0) as u32;
    let (width, height) = (dimension("videoWidth"), dimension("videoHeight"));
    if width == 0 || height == 0 {
        return;
    }
    let (resized, first) = {
        let mut s = state.borrow_mut();
        let resized = s.canvas.width() != width || s.canvas.height() != height;
        if resized {
            s.canvas.set_width(width);
            s.canvas.set_height(height);
            s.context.set_image_smoothing_enabled(false);
        }
        let drawn = call_method(&s.context, "drawImage", &[video.clone().into(), 0.into(), 0.into()]).is_ok();
        let first = drawn && {
            s.stats.frames += 1;
            s.stats.frames == 1
        };
        (resized.then(|| s.on_resize.clone()), first.then(|| s.on_first_frame.clone()))
    };
    if let Some(on_resize) = resized {
        on_resize();
    }
    if let Some(on_first_frame) = first {
        on_first_frame();
    }
}

/// Puts H.264 first (the server answers with nothing else), without the codecs a browser
/// cannot use for receiving.
fn prefer_h264(transceiver: &JsValue) {
    let Ok(receiver) = Reflect::get(&js_sys::global(), &"RTCRtpReceiver".into()) else { return };
    let Ok(caps) = call_method(&receiver, "getCapabilities", &["video".into()]) else { return };
    let Ok(codecs) = Reflect::get(&caps, &"codecs".into()) else { return };
    let codecs = Array::from(&codecs);
    let preferred: Array = codecs
        .iter()
        .filter(|c| mime_type(c).eq_ignore_ascii_case("video/H264"))
        .chain(codecs.iter().filter(|c| mime_type(c).eq_ignore_ascii_case("video/rtx")))
        .collect();
    if preferred.length() > 0 {
        let _ = call_method(transceiver, "setCodecPreferences", &[preferred.into()]);
    }
}

async fn promise(value: Result<JsValue, JsValue>) -> Result<JsValue, VideoError> {
    let value = value.map_err(|e| VideoError::Other(error_message(&e)))?;
    match value.dyn_into::<Promise>() {
        Ok(p) => JsFuture::from(p).await.map_err(|e| VideoError::Other(error_message(&e))),
        Err(value) => Ok(value),
    }
}

fn set(target: &JsValue, key: &str, value: &JsValue) {
    let _ = Reflect::set(target, &key.into(), value);
}
