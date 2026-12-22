//! The viewer page: the remote screen, keyboard and mouse input, the toolbar menus, USB and
//! agent state, and the video loop that keeps a stream running.

use std::cell::{Cell, RefCell};
use std::collections::{BTreeSet, HashMap, HashSet};
use std::rc::Rc;

use js_sys::{Function, Object, Promise, Reflect};
use usbkvm_api::{AgentsStateResponse, Event as KvmEvent, KeyEvent, KeyboardLedsResponse, KvmInfoResponse, PointerEventItem, PointerType, UsbStateResponse};
use wasm_bindgen::JsCast;
use wasm_bindgen::prelude::*;
use wasm_bindgen_futures::JsFuture;
use web_sys::{
    AbortController, ClipboardEvent, Element, Event, HtmlButtonElement, HtmlCanvasElement, HtmlDialogElement, HtmlDivElement, HtmlElement, HtmlInputElement,
    HtmlOptionElement, HtmlSelectElement, HtmlSpanElement, HtmlTextAreaElement, KeyboardEvent, MouseEvent, Node, Touch, TouchEvent, WheelEvent,
};

use crate::api;
use crate::dom::{
    CAPTURE, CAPTURE_ACTIVE, Opts, await_if_promise, body, by_id, call_method, clear_timeout, close_drop, confirm, console_error, console_warn, debug,
    document, error_message, error_name, has_class, has_touchscreen, ignore, init_drop, listener, media_matches, now, on, on_async_click, on_touch_click,
    query_all, set_timeout, sleep, spawn, targets, toggle_class, window,
};
use crate::http::{Req, Res, fetch};
use crate::input_queue::{Hooks as InputHooks, Input, InputQueue};
use crate::keys::{self, KeyboardLayout, MODIFIER_USAGES};
use crate::notice;
use crate::overlay::{self, on_screen_size_changed};
use crate::phone_keyboard;
use crate::pi_settings;
use crate::pointer::{self, clamp_to_screen, pixel_at, relative_moves};
use crate::settings;
use crate::video::{H264, Hooks, VideoError, mjpeg, webrtc};

const REPLUG_WARNING: &str = "Rapid USB re-plugs can hang Windows: wait a few minutes between them.";
/// A stream that has not painted its first frame by then counts as failed.
const FIRST_FRAME_TIMEOUT_MS: i32 = 10000;
/// A page hidden for this long stops its stream: switching tabs back sooner needs no new one.
const HIDDEN_STREAM_MS: i32 = 30000;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Codec {
    Auto,
    H264,
    Jpeg,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Active {
    H264,
    Jpeg,
}

struct Video {
    abort: AbortController,
    /// None: the server's default
    quality: Option<u8>,
    /// None: the server's default
    subsampling: Option<String>,
    codec: Codec,
    /// The stream running now, or the last one while the next waits
    active: Option<Active>,
    h264: H264,
    /// Ends the wait before the next attempt after a failure
    retry_now: Option<Function>,
}

/// Touch gestures on the screen: taps click, a long press right-clicks, tap and drag drags.
#[derive(Default)]
struct Touches {
    /// Touches at the start of the current gesture, while it can still be a tap.
    start: Cell<Option<u32>>,
    left_click_timeout: Cell<i32>,
    right_click_timeout: Cell<i32>,
    last_start_time: Cell<f64>,
    last_end_time: Cell<f64>,
}

struct App {
    screen_container: HtmlDivElement,
    screen_canvas: HtmlCanvasElement,
    pointer_type_select: HtmlSelectElement,
    pointer_enabled_checkbox: HtmlInputElement,
    pointer_move_late_checkbox: HtmlInputElement,
    show_local_pointer_checkbox: HtmlInputElement,
    keyboard_enabled_checkbox: HtmlInputElement,
    keyboard_layout_select: HtmlSelectElement,
    send_text_input: HtmlTextAreaElement,
    send_text_button: HtmlButtonElement,
    fit_screen_checkbox: HtmlInputElement,
    toggle_fullscreen_button: HtmlButtonElement,
    mjpeg_quality_input: HtmlInputElement,
    mjpeg_subsampling_select: HtmlSelectElement,
    video_codec_select: HtmlSelectElement,
    video_codec_status: HtmlSpanElement,
    video_codec_warning: HtmlDivElement,
    video_codec_warning_text: HtmlDivElement,
    mjpeg_quality_range: HtmlInputElement,
    no_signal_cause: HtmlDivElement,
    retry_video_button: HtmlButtonElement,
    toolbar_handle: HtmlButtonElement,
    caps_lock_button: HtmlButtonElement,
    num_lock_button: HtmlButtonElement,
    toolbar_panel: HtmlDivElement,
    attach_usb_button: HtmlButtonElement,
    detach_usb_button: HtmlButtonElement,
    agent_status: HtmlSpanElement,
    agents_button: HtmlButtonElement,
    hide_toolbar_button: HtmlButtonElement,
    show_keys_panel_checkbox: HtmlInputElement,
    overlay_area: HtmlDivElement,
    pause_agents_checkbox: HtmlInputElement,
    soft_keyboard_button: HtmlButtonElement,
    /// Has the focus, instead of the canvas, while the phone keyboard is open.
    phone_keyboard: HtmlTextAreaElement,
    virtual_keys: Vec<(HtmlButtonElement, String)>,
    is_mac: bool,

    /// From /kvm/info: the web UI may switch the mouse type and disconnect USB.
    replug_allowed: Cell<bool>,
    /// The mouse function the host sees, from the server.
    server_pointer_type: Cell<PointerType>,
    /// The canvas shows the current stream (its first frame arrived): pointer input lands where it looks.
    video_live: Cell<bool>,
    usb_attached: Cell<bool>,
    video: RefCell<Video>,
    /// Keeps this computer's screen on while the video runs.
    wake_lock: RefCell<Option<JsValue>>,
    keyboard: Rc<InputQueue<KeyEvent>>,
    mouse: Rc<InputQueue<PointerEventItem>>,
    phone_field: RefCell<phone_keyboard::Field>,
    phone_composing: Cell<bool>,
    /// Events that press or release a modifier (Ctrl, Shift, Alt, Win), and clicks and wheel
    /// notches, that did not reach the host yet: neither overtakes the other.
    modifiers_on_the_way: Cell<u32>,
    clicks_on_the_way: Cell<u32>,
    /// Texts being typed: while one goes on, the page is in use.
    texts_on_the_way: Cell<u32>,
    /// Caps Lock is on at the remote computer.
    caps_lock: Cell<bool>,
    /// Modifiers released on the remote computer for a paste: their key-up is not sent again.
    released_for_paste: RefCell<HashSet<u8>>,
    /// When the paste shortcut was pressed, until the browser's paste event (or the clipboard read) takes it.
    paste_requested_at: Cell<f64>,
    pointer_down: RefCell<Vec<i16>>,
    pointer_position: Cell<(f64, f64)>,
    last_move_position: Cell<(f64, f64)>,
    screen_got_focus_by_pointer: Cell<bool>,
    touches: Touches,
    wheel: Cell<pointer::Wheel>,
    agent_idle_timer: Cell<i32>,
    layouts: RefCell<HashMap<String, Rc<KeyboardLayout>>>,
}

thread_local! {
    static APP: &'static App = Box::leak(Box::new(App::new()));
}

fn app() -> &'static App {
    APP.with(|a| *a)
}

impl App {
    fn new() -> Self {
        let platform = window().navigator().platform().unwrap_or_default();
        Self {
            screen_container: by_id("screen-frame"),
            screen_canvas: by_id("screen-canvas"),
            pointer_type_select: by_id("pointer-mode"),
            pointer_enabled_checkbox: by_id("send-pointer"),
            pointer_move_late_checkbox: by_id("pointer-on-press"),
            show_local_pointer_checkbox: by_id("local-cursor"),
            keyboard_enabled_checkbox: by_id("send-keyboard"),
            keyboard_layout_select: by_id("layout-select"),
            send_text_input: by_id("type-text"),
            send_text_button: by_id("type-text-send"),
            fit_screen_checkbox: by_id("fit-to-window"),
            toggle_fullscreen_button: by_id("fullscreen-toggle"),
            mjpeg_quality_input: by_id("jpeg-quality"),
            mjpeg_subsampling_select: by_id("jpeg-chroma"),
            video_codec_select: by_id("videoCodecSelect"),
            video_codec_status: by_id("videoCodecStatus"),
            video_codec_warning: by_id("videoCodecWarning"),
            video_codec_warning_text: by_id("videoCodecWarningText"),
            mjpeg_quality_range: by_id("jpeg-quality-range"),
            no_signal_cause: by_id("noSignalCause"),
            retry_video_button: by_id("retryVideoButton"),
            toolbar_handle: by_id("toolbarHandle"),
            caps_lock_button: by_id("caps-lock"),
            num_lock_button: by_id("num-lock"),
            toolbar_panel: by_id("tool-panel"),
            attach_usb_button: by_id("usb-attach"),
            detach_usb_button: by_id("usb-detach"),
            agent_status: by_id("agentStatus"),
            agents_button: by_id("agentsButton"),
            hide_toolbar_button: by_id("hideToolbarButton"),
            show_keys_panel_checkbox: by_id("key-panel-visible"),
            overlay_area: by_id("key-panel-area"),
            pause_agents_checkbox: by_id("pauseAgentsCheckbox"),
            soft_keyboard_button: by_id("softKeyboardButton"),
            phone_keyboard: by_id("phoneKeyboard"),
            virtual_keys: query_all::<HtmlButtonElement>("button[data-vkey]")
                .into_iter()
                .map(|b| {
                    let vkey = b.get_attribute("data-vkey").unwrap_or_default();
                    (b, vkey)
                })
                .collect(),
            is_mac: ["Mac", "iPhone", "iPad"].iter().any(|p| platform.contains(p)),
            replug_allowed: Cell::new(false),
            server_pointer_type: Cell::new(PointerType::AbsoluteMouse),
            video_live: Cell::new(false),
            usb_attached: Cell::new(false),
            video: RefCell::new(Video {
                abort: AbortController::new().expect("AbortController"),
                quality: None,
                subsampling: None,
                codec: Codec::Auto,
                active: None,
                h264: H264::new(webrtc::unsupported_reason()),
                retry_now: None,
            }),
            wake_lock: RefCell::new(None),
            keyboard: InputQueue::new(InputHooks {
                post: Box::new(|events, outlives_page| {
                    Box::pin(async move {
                        api::send_keyboard(events, outlives_page).await?;
                        // Only what arrived counts: a request that hangs does not keep the page open.
                        if app().texts_on_the_way.get() > 0 && !crate::lock::is_locked() {
                            crate::idle::record_input();
                        }
                        Ok(())
                    })
                }),
                spawn: Box::new(spawn),
                sleep: Box::new(|ms| Box::pin(sleep(ms))),
                merge: Box::new(|_, _, _| false),
                changed: Box::new(update_key_buttons),
            }),
            mouse: InputQueue::new(InputHooks {
                post: Box::new(|events, outlives_page| Box::pin(api::send_pointer(selected_pointer_type(), events, outlives_page))),
                spawn: Box::new(spawn),
                sleep: Box::new(|ms| Box::pin(sleep(ms))),
                merge: Box::new(|last, next, pressed| pointer::merge_moves(selected_pointer_type(), last, next, pressed)),
                changed: Box::new(|| {}),
            }),
            phone_field: RefCell::default(),
            phone_composing: Cell::new(false),
            modifiers_on_the_way: Cell::new(0),
            clicks_on_the_way: Cell::new(0),
            texts_on_the_way: Cell::new(0),
            caps_lock: Cell::new(false),
            released_for_paste: RefCell::new(HashSet::new()),
            paste_requested_at: Cell::new(0.0),
            pointer_down: RefCell::new(Vec::new()),
            pointer_position: Cell::new((f64::NAN, f64::NAN)),
            last_move_position: Cell::new((f64::NAN, f64::NAN)),
            screen_got_focus_by_pointer: Cell::new(false),
            touches: Touches { last_start_time: Cell::new(f64::NAN), last_end_time: Cell::new(f64::NAN), ..Default::default() },
            wheel: Cell::default(),
            agent_idle_timer: Cell::new(0),
            layouts: RefCell::new(HashMap::new()),
        }
    }

    fn canvas_value(&self) -> JsValue {
        self.screen_canvas.clone().into()
    }

    fn keyboard_usable(&self) -> bool {
        self.keyboard_enabled_checkbox.checked() && self.usb_attached.get()
    }

    fn abort_video(&self) {
        self.video.borrow().abort.abort();
    }

    /// Connects again at once, with the current settings.
    fn restart_video(&self) {
        self.abort_video();
        let retry = self.video.borrow_mut().retry_now.take();
        if let Some(retry) = retry {
            let _ = retry.call0(&JsValue::NULL);
        }
    }

    fn video_aborted(&self) -> bool {
        self.video.borrow().abort.signal().aborted()
    }
}

fn set_attr(element: &Element, name: &str, value: Option<&str>) {
    match value {
        Some(v) => {
            let _ = element.set_attribute(name, v);
        }
        None => {
            let _ = element.remove_attribute(name);
        }
    }
}

fn capitalize(s: &str) -> String {
    let mut chars = s.chars();
    chars.next().map(|c| c.to_uppercase().chain(chars).collect()).unwrap_or_default()
}

fn decapitalize(s: &str) -> String {
    let mut chars = s.chars();
    chars.next().map(|c| c.to_lowercase().chain(chars).collect()).unwrap_or_default()
}

// ---- video status ----

/// Shows which codec runs and, apart, why H.264 is not used when it was wanted.
fn set_video_codec_status(codec: &str, detail: Option<&str>) {
    let a = app();
    a.video_codec_status.set_text_content(Some(codec));
    by_id::<HtmlDivElement>("videoStatsDetail").set_text_content(detail);
    let reason = {
        let video = a.video.borrow();
        video.h264.unavailable().filter(|_| codec.starts_with("JPEG") && video.codec != Codec::Jpeg).map(describe_h264_problem)
    };
    a.video_codec_warning_text.set_text_content(reason.as_deref().map(capitalize).as_deref());
    toggle_class(&a.video_codec_warning, "hidden", reason.is_none());
}

fn describe_h264_problem(reason: &str) -> String {
    let status = reason
        .strip_prefix("The server offers no H.264 stream (")
        .and_then(|r| r.strip_suffix(')'))
        .filter(|s| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()));
    match status {
        Some(status) => format!("server returned {status}"),
        None => decapitalize(reason),
    }
}

fn set_video_retrying() {
    set_attr(&body(), "data-video-state", Some("reconnecting"));
}

fn set_video_failed(failed: bool, cause: Option<&str>) {
    if failed {
        set_attr(&body(), "data-video", Some("failed"));
        by_id::<HtmlSpanElement>("screenResolution").set_text_content(Some("No signal"));
        app().no_signal_cause.set_text_content(Some(&describe_stream_error(cause)));
    } else {
        set_attr(&body(), "data-video", None);
    }
}

/// The stream fetches fail with "<status> <statusText>" for HTTP errors: say what the server
/// returned, like the H.264 warning does; other errors are shown as they are.
fn describe_stream_error(cause: Option<&str>) -> String {
    match cause {
        None | Some("") => "The screen stream is not available.".into(),
        Some(cause) if cause.len() >= 3 && cause.as_bytes()[..3].iter().all(u8::is_ascii_digit) && !cause.contains('\n') => {
            format!("Video server error (HTTP {})", &cause[..3])
        }
        Some(cause) => format!("Stream error: {cause}"),
    }
}

fn update_resolution() {
    let canvas = &app().screen_canvas;
    by_id::<HtmlSpanElement>("screenResolution").set_text_content(Some(&format!("{} × {}", canvas.width(), canvas.height())));
}

fn set_quality_range(value: &str) {
    app().mjpeg_quality_range.set_value(value);
}

fn screen_has_focus() -> bool {
    let a = app();
    let focused = document().active_element().is_some_and(|e| e == **a.screen_canvas || e == **a.phone_keyboard);
    focused && document().has_focus().unwrap_or(false)
}

/// Whether `event` was dispatched to the screen (or to the phone keyboard's field, which
/// stands for it).
fn targets_screen(event: &Event) -> bool {
    let a = app();
    targets(event, &a.canvas_value()) || targets(event, &a.phone_keyboard)
}

// ---- keyboard ----

/// Cmd+V on a Mac, Ctrl+Shift+V elsewhere: types the local clipboard (Ctrl+V still goes to
/// the remote computer).
fn is_paste_shortcut(event: &KeyboardEvent) -> bool {
    if event.code() != "KeyV" || event.alt_key() {
        return false;
    }
    if app().is_mac { event.meta_key() && !event.ctrl_key() } else { event.ctrl_key() && event.shift_key() && !event.meta_key() }
}

fn key_event_description(event: &KeyboardEvent) -> String {
    format!(
        "code={} key={} location={} ctrl={} shift={} alt={} meta={} repeat={}",
        event.code(),
        event.key(),
        event.location(),
        event.ctrl_key(),
        event.shift_key(),
        event.alt_key(),
        event.meta_key(),
        event.repeat()
    )
}

fn on_keyboard_key(event: &KeyboardEvent, is_down: bool) {
    let a = app();
    if !a.keyboard_usable() {
        return;
    }

    let layout = selected_layout();
    let scan_code = keys::hid_code_from_key_event(&event.code(), &event.key(), layout.as_deref());
    let pressed = a.keyboard.pressed();
    // The release of a key pressed on the remote computer always goes there, wherever the focus is.
    let releases = !is_down && pressed.contains(&scan_code);
    if !releases && !targets_screen(event) {
        return;
    }
    if is_paste_shortcut(event) && !releases {
        // Not prevented, so the browser fires its paste event with the clipboard.
        if is_down && !event.repeat() {
            request_paste();
        }
        return;
    }
    if targets(event, &a.phone_keyboard) {
        let shortcut = event.ctrl_key() || event.alt_key() || event.meta_key();
        if !keys::is_non_char_input(shortcut, &event.code(), &event.key()) && !releases {
            // Not prevented: it edits the field, and on_phone_input types the change.
            debug(|| format!("{} {}", if is_down { "charinput:keydown" } else { "charinput:keyup" }, key_event_description(event)));
            return;
        }
        leave_phone_word();
    }

    event.prevent_default();
    if event.repeat() || event.key() == "Process" {
        return;
    }
    if a.released_for_paste.borrow_mut().remove(&scan_code) && !is_down {
        return;
    }
    debug(|| format!("{} {} scanCode={scan_code}", if is_down { "keydown" } else { "keyup" }, key_event_description(event)));

    if scan_code == 0 {
        let name = if event.code().is_empty() { event.key() } else { event.code() };
        console_warn(&format!("Key '{name}' has no scan code defined"));
    } else {
        spawn(send_pressed_keys(keys::key_events(a.is_mac, event.meta_key(), scan_code, is_down, &pressed)));
    }
}

/// Empties the phone keyboard's field, with the caret at its end.
fn clear_phone_field() {
    let field = &app().phone_keyboard;
    app().phone_field.take();
    if field.value() != phone_keyboard::EMPTY {
        field.set_value(phone_keyboard::EMPTY);
    }
    let end = phone_keyboard::EMPTY.encode_utf16().count() as u32;
    let _ = field.set_selection_range(end, end);
}

fn phone_keyboard_open() -> bool {
    document().active_element().is_some_and(|e| e == **app().phone_keyboard)
}

/// A click or a key may move the remote cursor away from the word in the field, which can then
/// not be corrected. The field is emptied, unless the keyboard is composing the word in it.
fn leave_phone_word() {
    if !phone_keyboard_open() {
        return;
    }
    if app().phone_composing.get() {
        app().phone_field.borrow_mut().settle();
    } else {
        clear_phone_field();
    }
}

/// `codes` as key events, for the state of Caps Lock at the remote computer. While a modifier
/// is held they are a shortcut, which the Shift that undoes Caps Lock would change.
fn typed_events(codes: Vec<Vec<u8>>, layout: &str, modifier_held: bool) -> Vec<KeyEvent> {
    keys::codes_to_events(&keys::for_caps_lock(codes, layout, app().caps_lock.get() && !modifier_held))
}

fn modifier_held() -> bool {
    app().keyboard.pressed().iter().any(|usage| MODIFIER_USAGES.contains(usage))
}

/// Repeats on the remote computer what the phone keyboard changed in its field; `committed` when
/// it just ended the word it was composing.
fn on_phone_input(committed: bool) {
    let a = app();
    if !a.keyboard_usable() {
        clear_phone_field();
        return;
    }
    let id = a.keyboard_layout_select.value();
    if id.is_empty() {
        clear_phone_field();
        notice::show("Select the remote keyboard layout first (Settings > Keyboard).");
        return;
    }
    let Some(layout) = selected_layout() else {
        // The field keeps what is typed until the layout arrives.
        spawn(async move {
            match load_layout(&id).await {
                Ok(_) => on_phone_input(committed),
                Err(e) => {
                    clear_phone_field();
                    notice::show(&format!("Could not load the keyboard layout: {e}"));
                }
            }
        });
        return;
    };

    let value = a.phone_keyboard.value();
    let edit = a.phone_field.borrow_mut().edit(&value, &layout, committed);
    debug(|| format!("charinput value={value:?} scanCodes={:?}", edit.codes));
    if !edit.unsupported.is_empty() {
        notice::show(&format!("The remote layout cannot type {}", edit.unsupported));
    }
    if !edit.codes.is_empty() {
        spawn(send_keys_with_update(typed_events(edit.codes, &id, modifier_held())));
    }
    if !a.phone_composing.get() && a.phone_field.borrow().between_words() {
        clear_phone_field();
    }
}

/// Types `text` in the remote layout, first releasing the modifiers held on the remote
/// computer (a paste shortcut holds Cmd or Ctrl+Shift there). Returns false when nothing was
/// sent.
async fn type_text(text: &str, release_held: bool) -> bool {
    let a = app();
    let id = a.keyboard_layout_select.value();
    if id.is_empty() {
        notice::show("Select the remote keyboard layout first.");
        return false;
    }
    let layout = match load_layout(&id).await {
        Ok(layout) => layout,
        Err(e) => {
            notice::show(&format!("Could not load the keyboard layout: {e}"));
            return false;
        }
    };

    let text: Vec<u16> = text.replace("\r\n", "\n").replace('\r', "\n").encode_utf16().collect();
    let mut unsupported = Vec::new();
    let codes = keys::hid_codes_from_text(&text, &layout, &mut unsupported);
    let typed = typed_events(codes, &id, !release_held && modifier_held());
    if !unsupported.is_empty() {
        notice::show(&format!("Nothing sent: the remote layout cannot type {}", keys::characters_at(&text, &unsupported)));
        return false;
    } else if typed.is_empty() {
        return false;
    }

    if release_held {
        let held = a.keyboard.held();
        let modifiers: BTreeSet<u8> = held.iter().copied().filter(|usage| MODIFIER_USAGES.contains(usage)).collect();
        let release = keys::release_keys(&modifiers, &held);
        let released = in_order_with_clicks(!modifiers.is_empty(), move || a.keyboard.send(release));
        // When it fails, so does the text behind it, which says so.
        spawn(async move { drop(released.await) });
        a.released_for_paste.borrow_mut().extend(modifiers);
    }
    let _on_the_way = OnTheWay::new(&a.texts_on_the_way);
    send_keys_with_update(typed).await;
    true
}

fn request_paste() {
    let requested_at = js_sys::Date::now();
    app().paste_requested_at.set(requested_at);
    // Browsers that fire no paste event on the (not editable) screen: read the clipboard
    // instead, which may ask for permission.
    set_timeout(150, move || {
        if app().paste_requested_at.get() != requested_at {
            return;
        }
        app().paste_requested_at.set(0.0);
        spawn(async {
            match read_clipboard().await {
                Ok(text) => paste_text(&text).await,
                Err(e) => notice::show(&format!("Could not read the clipboard: {e}")),
            }
        });
    });
}

async fn read_clipboard() -> Res<String> {
    let clipboard = Reflect::get(&window().navigator(), &"clipboard".into()).map_err(|e| error_message(&e))?;
    let promise = call_method(&clipboard, "readText", &[]).map_err(|e| error_message(&e))?;
    let text = await_if_promise(promise).await.map_err(|e| error_message(&e))?;
    Ok(text.as_string().unwrap_or_default())
}

async fn paste_text(text: &str) {
    if text.is_empty() {
        notice::info("The clipboard has no text.");
        return;
    }
    let characters = text.chars().count();
    if characters > 2000 && !confirm(&format!("Type {characters} characters on the remote computer? It takes a while.")) {
        return;
    }
    type_text(text, true).await;
}

fn selected_layout() -> Option<Rc<KeyboardLayout>> {
    let id = app().keyboard_layout_select.value();
    if id.is_empty() { None } else { app().layouts.borrow().get(&id).cloned() }
}

/// Loads `/kvm/kbd/<id>.json` once; a failed load is tried again next time.
async fn load_layout(id: &str) -> Res<Rc<KeyboardLayout>> {
    let loaded = app().layouts.borrow().get(id).cloned();
    if let Some(layout) = loaded {
        return Ok(layout);
    }
    let response = fetch(&format!("/kvm/kbd/{id}.json"), Req { accept: Some("application/json"), ..Default::default() }).await?;
    crate::http::check_status(&response)?;
    let layout = Rc::new(KeyboardLayout::parse(&crate::http::text(&response).await?)?);
    app().layouts.borrow_mut().insert(id.to_owned(), layout.clone());
    Ok(layout)
}

/// Sends `events`, marking the pressed keys on the panel at once and unmarking the released
/// ones when they reached the host.
fn send_keys_with_update(events: Vec<KeyEvent>) -> impl Future<Output = ()> {
    let sent = app().keyboard.send(events);
    update_key_buttons();
    async move {
        if let Err(e) = sent.await {
            notice::show(&format!("Keyboard input failed: {e}"));
        }
    }
}

/// Counts something on its way while it lives.
struct OnTheWay(&'static Cell<u32>);

impl OnTheWay {
    fn new(count: &'static Cell<u32>) -> Self {
        count.set(count.get() + 1);
        Self(count)
    }
}

impl Drop for OnTheWay {
    fn drop(&mut self) {
        self.0.set(self.0.get() - 1);
    }
}

/// Queues keys with `send`. A modifier changes what a click does, so when they change one, the
/// clicks made before reach the host first ([`send_pointer`] does the same the other way round).
fn in_order_with_clicks<F: Future>(changes_modifiers: bool, send: impl FnOnce() -> F) -> impl Future<Output = F::Output> {
    let a = app();
    if changes_modifiers && a.clicks_on_the_way.get() > 0 {
        a.keyboard.wait_for(&a.mouse);
    }
    let on_the_way = changes_modifiers.then(|| OnTheWay::new(&a.modifiers_on_the_way));
    let sent = send();
    async move {
        let result = sent.await;
        drop(on_the_way);
        result
    }
}

/// Sends keys the user pressed or released.
fn send_pressed_keys(events: Vec<KeyEvent>) -> impl Future<Output = ()> {
    let changes_modifiers = keys::changes_modifiers(&events, &app().keyboard.pressed());
    in_order_with_clicks(changes_modifiers, || send_keys_with_update(events))
}

fn update_key_buttons() {
    let a = app();
    let down = a.keyboard.held();
    for (button, vkey) in &a.virtual_keys {
        let (name, toggle) = match vkey.strip_suffix(":toggle") {
            Some(name) => (name, true),
            None => (vkey.as_str(), false),
        };
        if name.is_empty() || !name.bytes().all(|b| b.is_ascii_alphanumeric()) {
            continue;
        }
        let usage = keys::js_key_to_hid(name, "");
        if usage != 0 {
            let pressed = down.contains(&usage);
            toggle_class(button, "pressed", pressed);
            if toggle {
                let _ = button.set_attribute("aria-pressed", if pressed { "true" } else { "false" });
            }
        }
    }
}

// ---- mouse ----

/// A coordinate for the server; NaN (no position yet) is left out.
fn coord(v: f64) -> Option<i16> {
    v.is_finite().then(|| v.round().clamp(-32768.0, 32767.0) as i16)
}

fn is_relative_pointer() -> bool {
    app().pointer_type_select.value() == "BootMouse"
}

/// The mouse function the host sees: input always goes there, so it never switches the USB device.
fn selected_pointer_type() -> PointerType {
    app().server_pointer_type.get()
}

/// The remote pixel at a point of the page, or the nearest one when it is outside the image.
fn position_at(client_x: i32, client_y: i32) -> (f64, f64) {
    let canvas = &app().screen_canvas;
    let rect = canvas.get_bounding_client_rect();
    (pixel_at(f64::from(client_x) - rect.left(), rect.width(), canvas.width()), pixel_at(f64::from(client_y) - rect.top(), rect.height(), canvas.height()))
}

fn set_pointer_position_from_mouse(event: &MouseEvent) {
    if !is_relative_pointer() {
        app().pointer_position.set(position_at(event.client_x(), event.client_y()));
    }
}

/// Moves the position as a finger moved (`dx`, `dy`) on the page.
fn move_pointer_position(dx: f64, dy: f64) {
    let canvas = &app().screen_canvas;
    let rect = canvas.get_bounding_client_rect();
    let (x, y) = app().pointer_position.get();
    app().pointer_position.set((
        clamp_to_screen(x + dx / rect.width() * f64::from(canvas.width()), canvas.width()),
        clamp_to_screen(y + dy / rect.height() * f64::from(canvas.height()), canvas.height()),
    ));
}

fn absolute_position() -> (Option<i16>, Option<i16>) {
    if is_relative_pointer() {
        (None, None)
    } else {
        let (x, y) = app().pointer_position.get();
        (coord(x), coord(y))
    }
}

/// Sends pointer events, reporting failures (once per message) instead of dropping them silently.
/// A click with Ctrl held waits until the Ctrl is there, and one made after it was released waits
/// for the release.
async fn send_pointer(events: Vec<PointerEventItem>) {
    let a = app();
    let clicks = events.iter().any(|event| event.wheel.is_some() || !event.changes().is_empty());
    if clicks && a.modifiers_on_the_way.get() > 0 {
        a.mouse.wait_for(&a.keyboard);
    }
    let _on_the_way = clicks.then(|| OnTheWay::new(&a.clicks_on_the_way));
    if events.iter().flat_map(Input::changes).any(|(_, is_down)| is_down) {
        leave_phone_word();
    }
    if let Err(e) = app().mouse.send(events).await {
        notice::show(&format!("Mouse input failed: {e}"));
    }
}

/// Shows the mouse type the host sees, without sending anything.
fn show_pointer_type(kind: PointerType) {
    let a = app();
    if a.server_pointer_type.replace(kind) != kind {
        a.mouse.forget();
    }
    a.pointer_type_select.set_value(match kind {
        PointerType::BootMouse => "BootMouse",
        PointerType::AbsoluteMouse => "AbsoluteMouse",
    });
    let relative = kind == PointerType::BootMouse;
    a.pointer_move_late_checkbox.set_disabled(relative);
    a.show_local_pointer_checkbox.set_disabled(relative);
    toggle_class(&a.screen_canvas, "pointer-relative", relative);
}

fn is_pointer_move_late() -> bool {
    let a = app();
    a.pointer_move_late_checkbox.checked() && a.pointer_down.borrow().is_empty() && !is_relative_pointer()
}

fn add_button(button: i16) {
    let mut down = app().pointer_down.borrow_mut();
    if !down.contains(&button) {
        down.push(button);
    }
}

fn remove_button(button: i16) -> bool {
    let mut down = app().pointer_down.borrow_mut();
    let found = down.iter().position(|&b| b == button);
    found.map(|i| down.remove(i)).is_some()
}

fn button_event(button: i16, is_down: bool) -> PointerEventItem {
    PointerEventItem {
        left: (button == 0).then_some(is_down),
        middle: (button == 1).then_some(is_down),
        right: (button == 2).then_some(is_down),
        ..Default::default()
    }
}

fn mouse_description(event: &MouseEvent) -> String {
    format!(
        "button={} buttons={} offsetX={} offsetY={} movementX={} movementY={}",
        event.button(),
        event.buttons(),
        event.offset_x(),
        event.offset_y(),
        event.movement_x(),
        event.movement_y()
    )
}

fn on_mouse_button(event: &MouseEvent, is_down: bool) {
    let a = app();
    if !(a.pointer_enabled_checkbox.checked() && screen_has_focus() && a.usb_attached.get()) || (is_down && !a.video_live.get()) {
        return;
    }
    debug(|| format!("{} {}", if is_down { "mousedown" } else { "mouseup" }, mouse_description(event)));

    let button = event.button();
    if is_down {
        add_button(button);
        event.prevent_default();
    } else if remove_button(button) {
        event.prevent_default();
    }

    if (0..=2).contains(&button) {
        set_pointer_position_from_mouse(event);
        let (x, y) = absolute_position();
        spawn(send_pointer(vec![PointerEventItem { x, y, ..button_event(button, is_down) }]));
    }
}

/// A touch click (`is_down` None: press and release) or press or release of `button`.
async fn on_touch_pointer_button(button: i16, is_down: Option<bool>) {
    let a = app();
    if !(a.pointer_enabled_checkbox.checked() && screen_has_focus() && a.usb_attached.get()) || (is_down != Some(false) && !a.video_live.get()) {
        return;
    }
    debug(|| {
        format!(
            "{} button={button}",
            match is_down {
                None => "touch:click",
                Some(true) => "touch:mousedown",
                Some(false) => "touch:mouseup",
            }
        )
    });
    match is_down {
        Some(true) => add_button(button),
        Some(false) => {
            remove_button(button);
        }
        None => {}
    }
    if (0..=2).contains(&button) {
        let events = match is_down {
            None => vec![button_event(button, true), button_event(button, false)],
            Some(down) => vec![button_event(button, down)],
        };
        send_pointer(events).await;
    }
}

fn on_mouse_move(event: &MouseEvent) {
    let a = app();
    if !(a.pointer_enabled_checkbox.checked() && screen_has_focus() && a.video_live.get()) || is_pointer_move_late() {
        return;
    }
    debug(|| format!("mousemove {}", mouse_description(event)));
    let events = match selected_pointer_type() {
        PointerType::BootMouse => relative_moves(event.movement_x(), event.movement_y()),
        PointerType::AbsoluteMouse => {
            set_pointer_position_from_mouse(event);
            let (x, y) = app().pointer_position.get();
            vec![PointerEventItem { x: coord(x), y: coord(y), ..Default::default() }]
        }
    };
    spawn(send_pointer(events));
}

fn on_touch_pointer_move(touch: &Touch) {
    let a = app();
    if !(a.pointer_enabled_checkbox.checked() && screen_has_focus() && a.video_live.get()) || is_pointer_move_late() {
        return;
    }
    let (client_x, client_y) = (f64::from(touch.client_x()), f64::from(touch.client_y()));
    debug(|| format!("touch:mousemove clientX={client_x} clientY={client_y}"));

    let (last_x, last_y) = a.last_move_position.get();
    let (dx, dy) = ((client_x - last_x).round(), (client_y - last_y).round());
    a.last_move_position.set((client_x, client_y));

    let events = match selected_pointer_type() {
        // Without a last position (NaN) this is no movement.
        PointerType::BootMouse => relative_moves(dx as i32, dy as i32),
        PointerType::AbsoluteMouse => {
            let (x, y) = a.pointer_position.get();
            if x.is_nan() || y.is_nan() {
                a.pointer_position.set(position_at(touch.client_x(), touch.client_y()));
            } else if dx.is_nan() || dy.is_nan() {
                return;
            } else {
                move_pointer_position(dx, dy);
            }
            let (x, y) = a.pointer_position.get();
            vec![PointerEventItem { x: coord(x), y: coord(y), ..Default::default() }]
        }
    };
    spawn(send_pointer(events));
}

/// The user picked another mouse type: switching it re-plugs the USB device, so confirm first.
async fn on_change_pointer_type() {
    let a = app();
    let wanted = match a.pointer_type_select.value().as_str() {
        "BootMouse" => PointerType::BootMouse,
        "AbsoluteMouse" => PointerType::AbsoluteMouse,
        _ => return,
    };
    if wanted == a.server_pointer_type.get() {
        return;
    }
    if !confirm(&format!("Switch the mouse type? This re-plugs the whole USB device, display included. {REPLUG_WARNING}")) {
        show_pointer_type(a.server_pointer_type.get());
        return;
    }
    a.pointer_type_select.set_disabled(true);
    let _ = a.mouse.release_all().await;
    match api::switch_pointer(wanted).await {
        Ok(()) => show_pointer_type(wanted),
        Err(e) => {
            notice::show(&format!("Could not switch the mouse type: {e}"));
            show_pointer_type(a.server_pointer_type.get());
        }
    }
    a.pointer_type_select.set_disabled(!a.replug_allowed.get());
}

async fn release_all_input() {
    let a = app();
    let modifier_held = a.keyboard.held().iter().any(|usage| MODIFIER_USAGES.contains(usage));
    let keys = in_order_with_clicks(modifier_held, || a.keyboard.release_all());
    let buttons = release_buttons();
    if let Err(e) = keys.await {
        notice::show(&format!("Could not release the keys: {e}"));
    }
    buttons.await;
}

/// Sends the release of every mouse button held at once, and waits for it.
fn release_buttons() -> impl Future<Output = ()> {
    let a = app();
    a.pointer_down.borrow_mut().clear();
    let released = a.mouse.release_all();
    async move {
        if let Err(e) = released.await {
            notice::show(&format!("Could not release the mouse buttons: {e}"));
        }
    }
}

/// The page is going (closed, reloaded or left): what it holds would stay held.
fn release_all_input_on_exit() {
    let a = app();
    a.keyboard.release_on_exit();
    a.mouse.release_on_exit();
}

async fn lock_pointer_if_necessary() {
    if !is_relative_pointer() || has_touchscreen() {
        return;
    }
    let canvas = app().canvas_value();
    let options = Object::new();
    let _ = Reflect::set(&options, &"unadjustedMovement".into(), &true.into());
    let locked = match call_method(&canvas, "requestPointerLock", &[options.into()]) {
        Ok(result) => await_if_promise(result).await,
        Err(e) => Err(e),
    };
    if let Err(e) = locked
        && error_name(&e) == "NotSupportedError"
        && let Ok(result) = call_method(&canvas, "requestPointerLock", &[])
    {
        let _ = await_if_promise(result).await;
    }
}

// ---- server state ----

fn on_usb_state_change(state: &UsbStateResponse) {
    let a = app();
    a.usb_attached.set(state.attached);
    a.detach_usb_button.set_disabled(!state.attached || !a.replug_allowed.get());
    set_attr(&body(), "data-usb-attached", Some(if state.attached { "1" } else { "0" }));
    show_pointer_type(if state.absolute_mouse { PointerType::AbsoluteMouse } else { PointerType::BootMouse });
}

/// Settings the server decides: the mouse type and USB controls stay locked without --allow-replug.
fn on_kvm_info(info: &KvmInfoResponse) {
    let a = app();
    pi_settings::on_info(info);
    crate::idle::set_password(info.password_set);
    a.replug_allowed.set(info.replug_allowed);
    a.pointer_type_select.set_disabled(!info.replug_allowed);
    a.pointer_type_select.set_title(if info.replug_allowed {
        "Switching re-plugs the USB device"
    } else {
        "Locked: switching re-plugs the USB device (start the server with --allow-replug to allow it)"
    });
    a.detach_usb_button.set_disabled(!a.usb_attached.get() || !info.replug_allowed);
    // Without --allow-replug the server refuses it: the button is left out instead of shown locked.
    toggle_class(&by_id::<HtmlElement>("usbReplugControls"), "hidden", !info.replug_allowed);
    toggle_class(&by_id::<HtmlElement>("usbReplugUnavailable"), "hidden", info.replug_allowed);
    on_agents_state(&info.agents);

    // The host's layout is the default until the user picks one (not saved: it follows the server).
    if a.keyboard_layout_select.value().is_empty() && !info.keyboard_layout.is_empty() {
        a.keyboard_layout_select.set_value(&info.keyboard_layout);
        dispatch_input(&a.send_text_input);
        let id = info.keyboard_layout.clone();
        spawn(async move {
            if let Err(e) = load_layout(&id).await {
                notice::show(&format!("Could not load the keyboard layout: {e}"));
            }
        });
    }
}

fn dispatch_input(element: &HtmlElement) {
    if let Ok(event) = Event::new("input") {
        let _ = element.dispatch_event(&event);
    }
}

fn on_agents_state(state: &AgentsStateResponse) {
    let a = app();
    a.pause_agents_checkbox.set_checked(state.paused);
    clear_timeout(a.agent_idle_timer.get());
    if state.active {
        let text = format!("Agent: {}", state.summary.as_deref().unwrap_or("working"));
        a.agent_status.set_text_content(Some(&text));
        a.agents_button.set_title(&text);
        set_attr(&body(), "data-agent", Some("active"));
    } else {
        // Batches come every few seconds: keep the indicator a moment so it does not flicker.
        let paused = state.paused;
        a.agent_idle_timer.set(set_timeout(if paused { 0 } else { 3000 }, move || {
            let a = app();
            if paused {
                a.agent_status.set_text_content(Some("Paused"));
                a.agents_button.set_title("AI agents: paused");
                set_attr(&body(), "data-agent", Some("paused"));
            } else {
                a.agent_status.set_text_content(Some("Idle"));
                a.agents_button.set_title("AI agents");
                set_attr(&body(), "data-agent", None);
            }
        }));
    }
}

fn on_keyboard_leds_change(leds: &KeyboardLedsResponse) {
    let a = app();
    a.caps_lock.set(leds.caps_lock);
    for (button, on) in [(&a.caps_lock_button, leds.caps_lock), (&a.num_lock_button, leds.num_lock)] {
        toggle_class(button, "locked", on);
        let _ = button.set_attribute("aria-pressed", if on { "true" } else { "false" });
    }
}

// ---- setup ----

fn add_options(select: &HtmlSelectElement, options: &[(&str, &str)]) {
    for (value, text) in options {
        let option: HtmlOptionElement = document().create_element("option").expect("option").unchecked_into();
        option.set_value(value);
        option.set_text_content(Some(text));
        let _ = select.append_child(&option);
    }
}

fn init() {
    let a = app();
    for drop in query_all::<HtmlElement>(".drop") {
        init_drop(&drop);
    }
    init_settings_drawer();
    pi_settings::init();
    crate::idle::init(
        &by_id("idle-lock-select"),
        || Box::pin(release_all_input()),
        || {
            app().abort_video();
            // The lock screen's button needs the cursor.
            document().exit_pointer_lock();
        },
    );

    // The server says which mouse the host sees (usb/state); the select only changes it on request.
    a.pointer_type_select.set_disabled(true);
    on(&a.pointer_type_select, "change", Opts::default(), |_: Event| spawn(on_change_pointer_type()));
    settings::link_checkbox("sendPointer", &a.pointer_enabled_checkbox, |_| {});
    settings::link_checkbox("pointerOnPress", &a.pointer_move_late_checkbox, |_| {});
    settings::link_checkbox("localCursor", &a.show_local_pointer_checkbox, |_| {});
    link_css_class("pointer-hidden", &a.show_local_pointer_checkbox, &a.screen_canvas, true);
    settings::link_checkbox("fitToWindow", &a.fit_screen_checkbox, |_| {
        set_timeout(1, on_screen_size_changed);
    });
    link_css_class("fit-screen", &a.fit_screen_checkbox, &a.screen_container, false);

    add_options(&a.keyboard_layout_select, keys::KEYBOARD_LAYOUTS);
    settings::link_checkbox("sendKeyboard", &a.keyboard_enabled_checkbox, |_| {});
    settings::link_select("layout", &a.keyboard_layout_select, |id| {
        if !id.is_empty() {
            spawn(async move {
                if let Err(e) = load_layout(&id).await {
                    console_error(&e);
                    notice::show(&format!("Could not load the keyboard layout: {e}"));
                }
            });
        }
    });
    on(&a.keyboard_layout_select, "change", Opts::default(), |_: Event| dispatch_input(&app().send_text_input));

    on(&a.mjpeg_quality_range, "input", Opts::default(), |_: Event| {
        let a = app();
        a.mjpeg_quality_input.set_value(&a.mjpeg_quality_range.value());
    });
    on(&a.mjpeg_quality_range, "change", Opts::default(), |_: Event| {
        let a = app();
        a.mjpeg_quality_input.set_value(&a.mjpeg_quality_range.value());
        if let Ok(event) = Event::new("change") {
            let _ = a.mjpeg_quality_input.dispatch_event(&event);
        }
    });
    on(&a.mjpeg_quality_input, "input", Opts::default(), |_: Event| set_quality_range(&app().mjpeg_quality_input.value()));

    settings::link_number("jpegQuality", &a.mjpeg_quality_input, 1..=100, |quality| {
        let a = app();
        set_quality_range(&quality.to_string());
        let restart = {
            let mut video = a.video.borrow_mut();
            video.quality = Some(quality);
            video.active == Some(Active::Jpeg)
        };
        if restart {
            a.restart_video();
        }
    });

    settings::link_select("jpegChroma", &a.mjpeg_subsampling_select, |value| {
        let a = app();
        let restart = {
            let mut video = a.video.borrow_mut();
            video.subsampling = Some(value);
            video.active == Some(Active::Jpeg)
        };
        if restart {
            a.restart_video();
        }
    });

    settings::link_select("videoCodec", &a.video_codec_select, |value| {
        let a = app();
        {
            let mut video = a.video.borrow_mut();
            video.codec = match value.as_str() {
                "h264" => Codec::H264,
                "jpeg" => Codec::Jpeg,
                _ => Codec::Auto,
            };
            // Choosing a codec again retries H.264.
            video.h264 = H264::new(webrtc::unsupported_reason());
        }
        a.restart_video();
    });

    settings::link_visibility_toggle("showToolPanel", &a.toolbar_handle, &a.toolbar_panel, "closed", |_| {
        on_screen_size_changed();
        let _ = by_id::<HtmlButtonElement>("pasteButton").focus();
    });
    settings::link_visibility_toggle("showToolPanel", &a.hide_toolbar_button, &a.toolbar_panel, "closed", |_| {
        close_drop(&by_id::<HtmlDivElement>("consoleMenu"));
        on_screen_size_changed();
        let _ = app().toolbar_handle.focus();
    });

    // The keys panel: on by default with a touch screen, where there is no keyboard for Ctrl or Esc.
    a.show_keys_panel_checkbox.set_checked(has_touchscreen() || media_matches("(max-width: 600px)"));
    let show_keys_panel = |visible: bool| {
        toggle_class(&app().overlay_area, "keys-off", !visible);
        set_attr(&by_id::<HtmlButtonElement>("keysButton"), "aria-pressed", Some(if visible { "true" } else { "false" }));
        on_screen_size_changed();
    };
    settings::link_checkbox("keyPanelVisible", &a.show_keys_panel_checkbox, show_keys_panel);
    show_keys_panel(a.show_keys_panel_checkbox.checked());

    on(&by_id::<HtmlButtonElement>("keysButton"), "click", Opts::default(), |_: Event| {
        let a = app();
        if !a.show_keys_panel_checkbox.checked() && a.overlay_area.class_list().contains("closed") {
            by_id::<HtmlButtonElement>("key-panel-grip").click();
        }
        a.show_keys_panel_checkbox.click();
    });

    on(&a.retry_video_button, "click", Opts::default(), |_: Event| {
        let a = app();
        a.video.borrow_mut().h264 = H264::new(webrtc::unsupported_reason());
        a.restart_video();
    });

    for name in ["contextmenu", "cut", "copy", "drop", "dragover"] {
        on(&a.screen_canvas, name, CAPTURE_ACTIVE, |event: Event| {
            event.prevent_default();
            event.stop_immediate_propagation();
        });
    }

    let paste_shortcut = if a.is_mac { "Cmd+V" } else { "Ctrl+Shift+V" };
    by_id::<HtmlDivElement>("pasteHint").set_text_content(Some(&format!("Focus the remote screen, then press {paste_shortcut} to type clipboard text.")));

    on(&window(), "paste", CAPTURE, |event: ClipboardEvent| {
        let a = app();
        // Only the paste shortcut pressed on the screen just now, not pastes into the text fields.
        let at = a.paste_requested_at.get();
        if at == 0.0 || js_sys::Date::now() - at > 1000.0 {
            return;
        }
        event.prevent_default();
        event.stop_immediate_propagation();
        a.paste_requested_at.set(0.0);
        let text = event.clipboard_data().and_then(|d| d.get_data("text/plain").ok()).unwrap_or_default();
        spawn(async move { paste_text(&text).await });
    });

    on(&a.toggle_fullscreen_button, "click", Opts::default(), |_: Event| {
        let (target, method): (JsValue, _) =
            if document().fullscreen_element().is_some() { (document().into(), "exitFullscreen") } else { (body().into(), "requestFullscreen") };
        let result = call_method(&target, method, &[]);
        spawn(async move {
            match result {
                Ok(result) => {
                    if await_if_promise(result).await.is_err() {
                        notice::show("The browser refused to change full screen mode.");
                    } else if document().fullscreen_element().is_some() {
                        lock_keyboard().await;
                    }
                }
                Err(_) => notice::show("Full screen is unavailable in this browser."),
            }
        });
    });

    init_keyboard_listeners();
    init_pointer_listeners();

    {
        let send_text_button = a.send_text_button.clone();
        let update = move || {
            let a = app();
            send_text_button.set_disabled(a.keyboard_layout_select.value().is_empty() || a.send_text_input.value().is_empty());
        };
        let update = Rc::new(update);
        for target in [a.keyboard_layout_select.unchecked_ref::<HtmlElement>(), a.send_text_input.unchecked_ref::<HtmlElement>()] {
            let update = update.clone();
            on(target, "input", Opts::default(), move |_: Event| update());
        }
        update();
    }
    on_async_click(&a.send_text_button, || async {
        type_text(&app().send_text_input.value(), false).await;
    });

    for (button, vkey) in &a.virtual_keys {
        let vkey = vkey.clone();
        on_async_click(button, move || {
            let vkey = vkey.clone();
            async move {
                let a = app();
                if !a.usb_attached.get() {
                    return;
                }
                if !screen_has_focus() {
                    let _ = a.screen_canvas.focus();
                }
                let events = keys::sequence_events(&vkey, &a.keyboard.held(), Some(20));
                match events {
                    Ok(events) => {
                        leave_phone_word();
                        send_pressed_keys(events).await;
                    }
                    Err(e) => console_error(&e),
                }
            }
        });
    }

    // The phone keyboard: a three-finger tap on the screen, or the keyboard key of the keys panel.
    let toggle_soft_keyboard = || {
        let a = app();
        if !a.keyboard_usable() {
            return;
        }
        let _ = if phone_keyboard_open() { a.screen_canvas.focus() } else { a.phone_keyboard.focus() };
    };
    // A key of the panel does not take the focus from the screen, which would close the keyboard.
    for button in a.virtual_keys.iter().map(|(button, _)| button).chain([&a.soft_keyboard_button]) {
        on(button, "mousedown", Opts::default(), |event: Event| event.prevent_default());
    }
    on_touch_click(&a.screen_container, |event| event.touches().length() == 3, toggle_soft_keyboard);
    on(&a.soft_keyboard_button, "click", Opts::default(), move |_: Event| toggle_soft_keyboard());

    on_async_click(&a.attach_usb_button, || async {
        match api::set_usb_attached(true, 10000).await {
            Ok(state) => {
                on_usb_state_change(&state);
                if !state.attached {
                    notice::show("The remote computer did not take the USB device within 10 seconds.");
                }
            }
            Err(e) => notice::show(&format!("Reconnecting USB failed: {e}")),
        }
    });

    on_async_click(&a.detach_usb_button, || async {
        if !confirm(&format!("Disconnect the whole USB device (display, keyboard and mouse)? {REPLUG_WARNING}")) {
            return;
        }
        release_all_input().await;
        match api::set_usb_attached(false, 10000).await {
            Ok(state) => {
                on_usb_state_change(&state);
                if state.attached {
                    notice::show("USB is still connected after 10 seconds.");
                } else {
                    by_id::<HtmlDialogElement>("settingsDrawer").close();
                }
            }
            Err(e) => notice::show(&format!("Disconnecting USB failed: {e}")),
        }
    });

    on(&a.pause_agents_checkbox, "change", Opts::default(), |_: Event| {
        spawn(async {
            let a = app();
            match api::set_agents_paused(a.pause_agents_checkbox.checked()).await {
                Ok(state) => on_agents_state(&state),
                Err(e) => {
                    a.pause_agents_checkbox.set_checked(!a.pause_agents_checkbox.checked());
                    notice::show(&format!("Could not change the agent pause: {e}"));
                }
            }
        });
    });
}

/// In full screen, keys the browser or the system would take (Esc, Ctrl+W, Alt+Tab, Win) go to
/// the page where the browser offers it (Chromium), until full screen ends.
async fn lock_keyboard() {
    let keyboard = Reflect::get(&window().navigator(), &"keyboard".into()).unwrap_or(JsValue::UNDEFINED);
    if let Ok(locked) = call_method(&keyboard, "lock", &[])
        && let Err(e) = await_if_promise(locked).await
    {
        console_warn(&format!("The browser keeps its keyboard shortcuts: {}", error_message(&e)));
    }
}

fn link_css_class(name: &'static str, input: &HtmlInputElement, target: &HtmlElement, inverse: bool) {
    let (input_el, target) = (input.clone(), target.clone());
    let update = move || {
        toggle_class(&target, name, input_el.checked() != inverse);
    };
    update();
    on(input, "change", Opts::default(), move |_: Event| update());
}

fn set_theme(theme: &str) {
    if let Some(root) = document().document_element() {
        set_attr(&root, "data-theme", Some(theme));
    }
}

fn init_settings_drawer() {
    let drawer: HtmlDialogElement = by_id("settingsDrawer");
    let button: HtmlButtonElement = by_id("settingsButton");
    let notices: HtmlElement = by_id("noticeArea");
    {
        let (drawer, notices) = (drawer.clone(), notices.clone());
        on(&button, "click", Opts::default(), move |_: Event| {
            if drawer.show_modal().is_ok() {
                let _ = drawer.append_child(&notices);
                on_settings_section_shown();
            }
        });
    }
    {
        let dialog = drawer.clone();
        on(&drawer, "click", Opts::default(), move |event: MouseEvent| {
            if targets(&event, dialog.as_ref()) && f64::from(event.client_x()) < dialog.get_bounding_client_rect().left() {
                dialog.close();
            }
        });
    }
    on(&drawer, "close", Opts::default(), move |_: Event| {
        if !by_id::<HtmlDialogElement>("settingsDrawer").open() {
            let _ = app().screen_container.append_child(&notices);
        }
    });
    let theme: HtmlSelectElement = by_id("theme-select");
    settings::link_select("theme", &theme, |value| set_theme(&value));

    for button in query_all::<HtmlButtonElement>("[data-settings-section]") {
        let target = button.get_attribute("aria-controls").expect("settings section");
        on(&button, "click", Opts::default(), move |_: Event| {
            for section in query_all::<HtmlElement>(".settings-section") {
                toggle_class(&section, "hidden", section.id() != target);
            }
            for button in query_all::<HtmlButtonElement>("[data-settings-section]") {
                let selected = button.get_attribute("aria-controls").as_deref() == Some(&target);
                set_attr(&button, "aria-current", selected.then_some("true"));
            }
            by_id::<HtmlElement>("settingsContent").set_scroll_top(0);
            on_settings_section_shown();
        });
    }
}

fn on_settings_section_shown() {
    if !has_class(&by_id::<HtmlElement>("settings-network"), "hidden") {
        pi_settings::on_network_opened();
    }
}

fn init_keyboard_listeners() {
    let a = app();
    on(&window(), "keydown", CAPTURE, |event: KeyboardEvent| {
        if targets_screen(&event) {
            event.stop_propagation();
            on_keyboard_key(&event, true);
        }
    });
    on(&window(), "keyup", CAPTURE, |event: KeyboardEvent| {
        if targets_screen(&event) {
            event.stop_propagation();
        }
        on_keyboard_key(&event, false);
    });

    let field = &a.phone_keyboard;
    on(field, "focus", Opts::default(), |_: Event| clear_phone_field());
    on(field, "input", Opts::default(), |_: Event| {
        let a = app();
        if a.phone_composing.get() && a.phone_field.borrow().cuts_settled(&a.phone_keyboard.value()) {
            // A Backspace, or a correction that ends the word: then compositionend comes right
            // after, and types it.
            set_timeout(0, || {
                if app().phone_composing.get() {
                    on_phone_input(false);
                }
            });
        } else {
            on_phone_input(false);
        }
    });
    on(field, "compositionstart", Opts::default(), |_: Event| app().phone_composing.set(true));
    on(field, "compositionend", Opts::default(), |_: Event| {
        app().phone_composing.set(false);
        // Browsers differ in whether the last input event comes before or after this one.
        set_timeout(0, || on_phone_input(true));
    });
}

fn reset_last_move() {
    app().last_move_position.set((f64::NAN, f64::NAN));
}

/// The touches turned out to be no tap, long press or drag (a pinch, or the system took them).
fn cancel_gesture() {
    let t = &app().touches;
    t.start.set(None);
    for timeout in [&t.left_click_timeout, &t.right_click_timeout] {
        clear_timeout(timeout.replace(0));
    }
    reset_last_move();
}

fn init_pointer_listeners() {
    let a = app();
    let canvas = &a.screen_canvas;

    // On the window: a drag goes on beside the image, along its edge.
    on(&window(), "mousemove", Opts::default(), |event: MouseEvent| {
        let a = app();
        if targets(&event, &a.canvas_value()) || !a.pointer_down.borrow().is_empty() {
            on_mouse_move(&event);
        }
    });

    on(canvas, "mousedown", CAPTURE, |event: MouseEvent| {
        if !screen_has_focus() {
            debug(|| "mousedown: screenGotFocusByPointer = true".into());
            app().screen_got_focus_by_pointer.set(true);
            return;
        }
        reset_last_move();
        on_mouse_button(&event, true);
    });

    on(&window(), "mouseup", CAPTURE, |event: MouseEvent| {
        let a = app();
        if a.screen_got_focus_by_pointer.get() {
            debug(|| "mouseup: screenGotFocusByPointer = false".into());
            a.screen_got_focus_by_pointer.set(false);
            return;
        }
        reset_last_move();
        if a.pointer_down.borrow().contains(&event.button()) {
            on_mouse_button(&event, false);
        }
    });

    on(canvas, "touchstart", Opts::default(), |event: TouchEvent| {
        let a = app();
        let t = &a.touches;
        if event.touches().length() == 1 && event.target_touches().length() == 1 {
            event.prevent_default();
            if !screen_has_focus() {
                let _ = a.screen_canvas.focus();
            }
            reset_last_move();
            if let Some(touch) = event.touches().get(0) {
                debug(|| format!("touchstart clientX={} clientY={}", touch.client_x(), touch.client_y()));
            }
            t.start.set(Some(event.touches().length()));

            let now = now();
            let had_click_timeout = t.left_click_timeout.get() != 0;
            clear_timeout(t.left_click_timeout.get());
            t.left_click_timeout.set(0);
            t.last_start_time.set(now);
            if now - t.last_end_time.get() < 300.0 && had_click_timeout {
                spawn(on_touch_pointer_button(0, Some(true)));
            } else {
                clear_timeout(t.right_click_timeout.get());
                t.right_click_timeout.set(set_timeout(800, || {
                    let t = &app().touches;
                    t.start.set(None);
                    t.right_click_timeout.set(0);
                    spawn(on_touch_pointer_button(2, None));
                }));
            }
        } else {
            cancel_gesture();
        }
    });

    on(canvas, "touchend", Opts::default(), |event: TouchEvent| {
        let a = app();
        let t = &a.touches;
        if event.touches().length() != 0 {
            return;
        }
        event.prevent_default();
        let touch_start = t.start.take();
        let now = now();
        t.last_end_time.set(now);
        reset_last_move();
        debug(|| format!("touchend {touch_start:?}"));

        clear_timeout(t.left_click_timeout.get());
        t.left_click_timeout.set(0);
        clear_timeout(t.right_click_timeout.get());
        t.right_click_timeout.set(0);

        let tap = touch_start == Some(1) && now - t.last_start_time.get() < 300.0;
        let held: Vec<i16> = a.pointer_down.borrow().clone();
        if !held.is_empty() {
            spawn(async move {
                for button in held {
                    on_touch_pointer_button(button, Some(false)).await;
                }
                if tap {
                    on_touch_pointer_button(0, None).await;
                }
            });
        } else if tap {
            t.left_click_timeout.set(set_timeout(300, || {
                app().touches.left_click_timeout.set(0);
                spawn(on_touch_pointer_button(0, None));
            }));
        }
    });

    on(canvas, "touchcancel", Opts::default(), |_: Event| {
        cancel_gesture();
        spawn(release_buttons());
    });

    on(canvas, "touchmove", Opts::default(), |event: TouchEvent| {
        let t = &app().touches;
        if event.touches().length() == 1 && event.target_touches().length() == 1 {
            t.start.set(None);
            clear_timeout(t.right_click_timeout.get());
            t.right_click_timeout.set(0);
            if let Some(touch) = event.touches().get(0) {
                on_touch_pointer_move(&touch);
            }
        }
    });

    on(&window(), "wheel", CAPTURE_ACTIVE, |event: WheelEvent| {
        let a = app();
        if !(a.pointer_enabled_checkbox.checked() && targets(&event, &a.canvas_value()) && screen_has_focus() && a.usb_attached.get()) {
            return;
        }
        event.prevent_default();
        event.stop_propagation();
        if !a.video_live.get() {
            return;
        }
        let mut wheel = a.wheel.get();
        let notches = wheel.notches(event.delta_y(), event.delta_mode(), now());
        a.wheel.set(wheel);
        if notches == 0 {
            return;
        }
        set_pointer_position_from_mouse(&event);
        let (x, y) = absolute_position();
        spawn(send_pointer(vec![PointerEventItem { wheel: Some(notches), x, y, ..Default::default() }]));
    });

    on(canvas, "focus", Opts::default(), |_: Event| {
        if app().screen_got_focus_by_pointer.get() {
            spawn(lock_pointer_if_necessary());
        }
    });

    on(canvas, "mouseenter", Opts::default(), |_: Event| {
        let locked = document().pointer_lock_element().is_some_and(|e| JsValue::from(e) == app().canvas_value());
        if screen_has_focus() && !locked {
            spawn(lock_pointer_if_necessary());
        }
    });

    on(&document(), "pointerlockchange", Opts::default(), |_: Event| {
        let a = app();
        let locked = document().pointer_lock_element().is_some_and(|e| JsValue::from(e) == a.canvas_value());
        if !locked {
            let _ = a.screen_canvas.blur();
        }
    });

    for element in [canvas.unchecked_ref::<HtmlElement>(), a.phone_keyboard.unchecked_ref()] {
        on(element, "blur", Opts::default(), |_: Event| {
            let a = app();
            let active: Option<Node> = document().active_element().map(Into::into);
            if !a.screen_container.contains(active.as_ref()) {
                set_timeout(500, || {
                    if !screen_has_focus() {
                        spawn(release_all_input());
                    }
                });
            }
        });
    }

    on(&window(), "blur", Opts::default(), |_: Event| spawn(release_all_input()));
    on(&window(), "pagehide", Opts::default(), |_: Event| release_all_input_on_exit());
}

// ---- video ----

async fn request_wake_lock() -> Option<JsValue> {
    let wake_lock = Reflect::get(&window().navigator(), &"wakeLock".into()).ok().filter(|w| !w.is_undefined() && !w.is_null())?;
    match call_method(&wake_lock, "request", &[]) {
        Ok(result) => match await_if_promise(result).await {
            Ok(lock) => Some(lock),
            Err(e) => {
                console_error(&error_message(&e));
                None
            }
        },
        Err(e) => {
            console_error(&error_message(&e));
            None
        }
    }
}

/// Keeps this computer's screen on while the video is live. Browsers drop the lock when the
/// page hides, so it is asked for again when it shows.
async fn hold_wake_lock() {
    if let Some(lock) = request_wake_lock().await {
        let a = app();
        release_wake_lock(if a.video_live.get() { a.wake_lock.replace(Some(lock)) } else { Some(lock) });
    }
}

fn release_wake_lock(lock: Option<JsValue>) {
    if let Some(lock) = lock
        && let Ok(released) = call_method(&lock, "release", &[])
        && let Ok(promise) = released.dyn_into::<Promise>()
    {
        ignore(&promise);
    }
}

/// Stops the stream while the page is hidden (nobody sees it, and a hidden page draws no
/// H.264 frame): at once when it shows nothing yet, else after [`HIDDEN_STREAM_MS`].
fn stop_video_while_hidden() {
    let timer = Cell::new(0);
    on(&document(), "visibilitychange", Opts::default(), move |_: Event| {
        clear_timeout(timer.replace(0));
        let a = app();
        if !document().hidden() {
            if a.video_live.get() {
                spawn(hold_wake_lock());
            }
        } else if a.video_live.get() {
            timer.set(set_timeout(HIDDEN_STREAM_MS, || app().abort_video()));
        } else {
            a.abort_video();
        }
    });
}

async fn wait_until_shown() {
    while document().hidden() {
        let mut _shown = None;
        let changed = Promise::new(&mut |resolve, _| {
            _shown = Some(listener(&document(), "visibilitychange", Opts::default(), move |_: Event| {
                let _ = resolve.call0(&JsValue::NULL);
            }));
        });
        let _ = JsFuture::from(changed).await;
    }
}

/// Waits `ms`, or less when the video is restarted.
async fn wait_for_retry(ms: i32) {
    let promise = Promise::new(&mut |resolve, _| {
        app().video.borrow_mut().retry_now = Some(resolve.clone());
        set_timeout(ms, move || {
            let _ = resolve.call0(&JsValue::NULL);
        });
    });
    let _ = JsFuture::from(promise).await;
    app().video.borrow_mut().retry_now = None;
}

/// Keeps a screen stream running while the page shows: H.264 when it can, else JPEG,
/// reconnecting after a failure with a growing wait.
async fn run_video() {
    let a = app();
    stop_video_while_hidden();
    // Streams in a row that ended or failed before showing a frame: the retry waits longer each time.
    let failures = Rc::new(Cell::new(0u32));
    let ever_live = Rc::new(Cell::new(false));
    let got_frame = Rc::new(Cell::new(false));
    let first_frame_timer = Rc::new(Cell::new(0));

    let hooks = Hooks {
        on_first_frame: {
            let (failures, ever_live, got_frame, first_frame_timer) = (failures.clone(), ever_live.clone(), got_frame.clone(), first_frame_timer.clone());
            Rc::new(move || {
                clear_timeout(first_frame_timer.get());
                got_frame.set(true);
                ever_live.set(true);
                failures.set(0);
                let a = app();
                {
                    let mut video = a.video.borrow_mut();
                    if video.active == Some(Active::H264) {
                        video.h264.on_frame();
                    }
                }
                a.video_live.set(true);
                spawn(hold_wake_lock());
                set_video_failed(false, None);
                set_attr(&body(), "data-video-state", Some("live"));
                update_resolution();
            })
        },
        on_resize: Rc::new(|| {
            update_resolution();
            on_screen_size_changed();
        }),
    };

    loop {
        got_frame.set(false);
        a.video_live.set(false);
        if ever_live.get() {
            // The canvas keeps the last image: say it is not live, and hold pointer input until the new stream paints.
            set_video_retrying();
        }
        wait_until_shown().await;

        let use_h264 = {
            let video = a.video.borrow();
            video.codec != Codec::Jpeg && video.h264.unavailable().is_none()
        };
        let stalled = Rc::new(Cell::new(false));
        let controller = AbortController::new().expect("AbortController");
        a.video.borrow_mut().abort = controller.clone();
        {
            let (stalled, controller) = (stalled.clone(), controller.clone());
            first_frame_timer.set(set_timeout(FIRST_FRAME_TIMEOUT_MS, move || {
                stalled.set(true);
                controller.abort();
            }));
        }
        let signal = controller.signal();

        let result: Result<(), VideoError> = if use_h264 {
            a.video.borrow_mut().active = Some(Active::H264);
            set_video_codec_status("H.264 (connecting)", None);
            let last = Rc::new(Cell::new((0u64, 0u64)));
            let options = webrtc::Options {
                signal: &signal,
                hooks: &hooks,
                on_stats: Rc::new(move |stats: &webrtc::Stats| {
                    // About once a second: frames and bytes since the last call.
                    let (frames, bytes) = last.get();
                    let fps = stats.frames - frames;
                    let k_bps = stats.bytes.saturating_sub(bytes) as f64 / 1000.0;
                    last.set((stats.frames, stats.bytes));
                    set_video_codec_status(
                        &format!("H.264, {fps} fps, {k_bps:.0} kB/s, buffer {:.0} ms", stats.jitter_buffer_ms),
                        Some(&format!(
                            "WebRTC, decoder {}, decode {:.1} ms; {} keyframes, {} packets lost",
                            if stats.decoder.is_empty() { "unknown" } else { &stats.decoder },
                            stats.decode_ms,
                            stats.key_frames,
                            stats.packets_lost
                        )),
                    );
                    debug(|| format!("webrtc frames={} bytes={} keyFrames={} packetsLost={}", stats.frames, stats.bytes, stats.key_frames, stats.packets_lost));
                }),
            };
            match webrtc::stream(&a.screen_canvas, options).await {
                Ok(0) if stalled.get() || !a.video_aborted() => Err(VideoError::Other(if stalled.get() {
                    "The H.264 stream showed no frame in 10 seconds".into()
                } else {
                    "The H.264 stream ended before showing a frame".into()
                })),
                Ok(_) => Ok(()),
                Err(e) => Err(e),
            }
        } else {
            a.video.borrow_mut().active = Some(Active::Jpeg);
            set_video_codec_status("JPEG", None);
            match stream_jpeg(&signal, &hooks).await {
                Ok(()) if !got_frame.get() && (stalled.get() || !a.video_aborted()) => Err(VideoError::Other(if stalled.get() {
                    "The JPEG stream showed no frame in 10 seconds".into()
                } else {
                    "The JPEG stream ended before showing a frame".into()
                })),
                Ok(()) => Ok(()),
                Err(e) => Err(VideoError::Other(e)),
            }
        };

        clear_timeout(first_frame_timer.get());
        a.video_live.set(false);
        release_wake_lock(a.wake_lock.take());
        if !use_h264 && (stalled.get() || !a.video_aborted()) {
            a.video.borrow_mut().h264.on_jpeg_end(webrtc::unsupported_reason());
        }
        match result {
            Ok(()) => {
                // A stream that ended after showing frames (the server restarted): reconnect
                // soon, with the image marked as not live meanwhile.
                if !a.video_aborted() {
                    set_video_retrying();
                    wait_for_retry(500).await;
                }
            }
            Err(mut e) => {
                if stalled.get() {
                    let message = format!("{} stream showed no frame in 10 seconds", if use_h264 { "The H.264" } else { "The JPEG" });
                    e = if matches!(e, VideoError::Unreachable(_)) { VideoError::Unreachable(message) } else { VideoError::Other(message) };
                }
                let failed = stalled.get() || !a.video_aborted();
                if use_h264 && failed {
                    let mut video = a.video.borrow_mut();
                    let auto = video.codec == Codec::Auto;
                    video.h264.on_failure(&e, auto);
                }
                if let VideoError::Unavailable(message) = &e {
                    // JPEG takes over at once.
                    console_warn(message);
                } else if failed {
                    console_error(e.message());
                    set_video_failed(true, Some(e.message()));
                    failures.set(failures.get() + 1);
                    let wait = (1000u64 << (failures.get() - 1).min(4)).min(10000) as i32;
                    wait_for_retry(wait).await;
                }
            }
        }
    }
}

async fn stream_jpeg(signal: &web_sys::AbortSignal, hooks: &Hooks) -> Res<()> {
    let a = app();
    let (quality, subsampling) = {
        let video = a.video.borrow();
        (video.quality, video.subsampling.clone())
    };
    let mut params = Vec::new();
    if let Some(quality) = quality {
        params.push(("quality", quality.to_string()));
    }
    if let Some(subsampling) = subsampling {
        params.push(("subsampling", subsampling));
    }
    let url = format!("/kvm/screen.mjpeg{}", crate::http::query(&params));
    let last = Rc::new(Cell::new((0u64, 0u64)));

    mjpeg::fetch_rects(
        &url,
        &a.screen_canvas,
        signal,
        hooks,
        |quality, subsampling| {
            // Show the server's defaults until the user picks something.
            let a = app();
            let (own_quality, own_subsampling) = {
                let video = a.video.borrow();
                (video.quality.is_some(), video.subsampling.is_some())
            };
            if let Some(quality) = quality.filter(|q| !q.is_empty() && !own_quality) {
                a.mjpeg_quality_input.set_value(&quality);
                set_quality_range(&quality);
            }
            if let Some(subsampling) = subsampling.filter(|s| !s.is_empty() && !own_subsampling) {
                a.mjpeg_subsampling_select.set_value(&subsampling);
            }
        },
        move |stats| {
            // About once a second: rectangles and bytes since the last call.
            let (images, bytes) = last.get();
            let k_bps = (stats.bytes - bytes) as f64 / 1000.0;
            last.set((stats.images, stats.bytes));
            set_video_codec_status(&format!("JPEG, {} images/s, {k_bps:.0} kB/s", stats.images - images), None);
        },
    )
    .await
}

async fn run_server_events() {
    let queue_id = RefCell::new(None);
    loop {
        let result = api::poll_events(
            &queue_id,
            |event| {
                debug(|| format!("server event {event:?}"));
                match event {
                    KvmEvent::UsbState(state) => on_usb_state_change(&state),
                    KvmEvent::KeyboardLeds(leds) => on_keyboard_leds_change(&leds),
                    KvmEvent::AgentsState(state) => on_agents_state(&state),
                }
            },
            async || {
                on_kvm_info(&api::kvm_info().await?);
                on_usb_state_change(&api::usb_state().await?);
                on_keyboard_leds_change(&api::keyboard_leds().await?);
                Ok(())
            },
        )
        .await;
        if let Err(e) = result {
            console_error(&e);
            sleep(1000).await;
        }
    }
}

pub fn start() {
    if let Some(theme) = settings::get_str("theme") {
        set_theme(&theme);
    }
    crate::lock::init();
    spawn(async {
        // The Pi's setup network offers only the Wi-Fi setup.
        if api::kvm_info().await.is_ok_and(|info| info.setup_network) {
            crate::setup::start();
            return;
        }
        init();
        overlay::init();
        spawn(run_video());
        spawn(run_server_events());
    });
}
