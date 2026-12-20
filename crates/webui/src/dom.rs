//! DOM helpers: element lookup, event listeners, timers, menus ("drops") and small
//! behaviors shared by the views.

use std::cell::{Cell, RefCell};
use std::future::Future;
use std::rc::Rc;

use js_sys::{Function, Promise, Reflect};
use wasm_bindgen::JsCast;
use wasm_bindgen::prelude::*;
use wasm_bindgen_futures::JsFuture;
use web_sys::{AddEventListenerOptions, Document, Element, Event, EventTarget, HtmlButtonElement, HtmlElement, Node, TouchEvent, Window};

pub fn window() -> Window {
    web_sys::window().expect("no window")
}

pub fn document() -> Document {
    window().document().expect("no document")
}

pub fn body() -> HtmlElement {
    document().body().expect("no body")
}

/// The element with `id`, of type `T`; panics (at startup) when the page does not have it.
pub fn by_id<T: JsCast>(id: &str) -> T {
    document().get_element_by_id(id).and_then(|e| e.dyn_into::<T>().ok()).unwrap_or_else(|| panic!("Element {id} not found or wrong type"))
}

/// Every element matching `selector`, each of type `T`; panics when there is none.
pub fn query_all<T: JsCast>(selector: &str) -> Vec<T> {
    let list = document().query_selector_all(selector).expect("invalid selector");
    let elements: Vec<T> = (0..list.length()).filter_map(|i| list.item(i)).filter_map(|n| n.dyn_into::<T>().ok()).collect();
    if elements.is_empty() || elements.len() != list.length() as usize {
        panic!("Elements {selector} not found or wrong type");
    }
    elements
}

#[derive(Clone, Copy, Default)]
pub struct Opts {
    pub capture: bool,
    /// None: the browser's default.
    pub passive: Option<bool>,
}

pub const CAPTURE: Opts = Opts { capture: true, passive: None };
pub const CAPTURE_PASSIVE: Opts = Opts { capture: true, passive: Some(true) };
pub const CAPTURE_ACTIVE: Opts = Opts { capture: true, passive: Some(false) };

/// A listener that can be removed again.
pub struct Listener {
    target: EventTarget,
    name: String,
    capture: bool,
    closure: Closure<dyn FnMut(Event)>,
}

impl Listener {
    pub fn remove(self) {
        let _ = self.target.remove_event_listener_with_callback_and_bool(&self.name, self.closure.as_ref().unchecked_ref(), self.capture);
    }
}

/// Adds a listener for events of type `E` and returns it.
pub fn listener<E: JsCast>(target: &EventTarget, name: &str, opts: Opts, mut f: impl FnMut(E) + 'static) -> Listener {
    let closure = Closure::<dyn FnMut(Event)>::new(move |event: Event| f(event.unchecked_into()));
    let options = AddEventListenerOptions::new();
    options.set_capture(opts.capture);
    if let Some(passive) = opts.passive {
        options.set_passive(passive);
    }
    target.add_event_listener_with_callback_and_add_event_listener_options(name, closure.as_ref().unchecked_ref(), &options).expect("addEventListener");
    Listener { target: target.clone(), name: name.to_owned(), capture: opts.capture, closure }
}

/// Adds a listener for the lifetime of the page.
pub fn on<E: JsCast>(target: &EventTarget, name: &str, opts: Opts, f: impl FnMut(E) + 'static) {
    std::mem::forget(listener(target, name, opts, f));
}

/// Whether `event` was dispatched to `element`.
pub fn targets(event: &Event, element: &JsValue) -> bool {
    event.target().is_some_and(|t| JsValue::from(t) == *element)
}

pub fn spawn(f: impl Future<Output = ()> + 'static) {
    wasm_bindgen_futures::spawn_local(f);
}

/// Runs `f` once after `ms`; the handle is for [`clear_timeout`] (0 is never a handle).
pub fn set_timeout(ms: i32, f: impl FnOnce() + 'static) -> i32 {
    let callback = Closure::once_into_js(f);
    window().set_timeout_with_callback_and_timeout_and_arguments_0(callback.unchecked_ref(), ms).expect("setTimeout")
}

pub fn clear_timeout(handle: i32) {
    if handle != 0 {
        window().clear_timeout_with_handle(handle);
    }
}

/// Runs `f` every `ms` until dropped.
pub struct Interval {
    handle: i32,
    _closure: Closure<dyn FnMut()>,
}

impl Interval {
    pub fn new(ms: i32, f: impl FnMut() + 'static) -> Self {
        let closure = Closure::<dyn FnMut()>::new(f);
        let handle = window().set_interval_with_callback_and_timeout_and_arguments_0(closure.as_ref().unchecked_ref(), ms).expect("setInterval");
        Self { handle, _closure: closure }
    }
}

impl Drop for Interval {
    fn drop(&mut self) {
        window().clear_interval_with_handle(self.handle);
    }
}

pub async fn sleep(ms: i32) {
    let promise = Promise::new(&mut |resolve, _| {
        window().set_timeout_with_callback_and_timeout_and_arguments_0(&resolve, ms).expect("setTimeout");
    });
    let _ = JsFuture::from(promise).await;
}

/// `performance.now()`.
pub fn now() -> f64 {
    window().performance().map_or_else(js_sys::Date::now, |p| p.now())
}

/// The message of a JavaScript error (or other thrown value), for a notice.
pub fn error_message(e: &JsValue) -> String {
    if let Some(error) = e.dyn_ref::<js_sys::Error>() {
        return error.message().into();
    }
    if let Some(s) = e.as_string() {
        return s;
    }
    js_sys::JSON::stringify(e).ok().and_then(|s| s.as_string()).unwrap_or_else(|| format!("{e:?}"))
}

/// The `name` of a thrown DOMException or Error.
pub fn error_name(e: &JsValue) -> String {
    Reflect::get(e, &"name".into()).ok().and_then(|n| n.as_string()).unwrap_or_default()
}

/// A number as JavaScript's `String(n)` writes it for the values the UI shows (integers
/// without a fraction).
pub fn js_num(n: f64) -> String {
    if n.fract() == 0.0 && n.abs() < 1e21 { format!("{}", n as i64) } else { format!("{n}") }
}

/// `parseFloat`: the number at the start of `s`, NaN when there is none.
pub fn parse_float(s: &str) -> f64 {
    let s = s.trim_start();
    let end = s
        .char_indices()
        .take_while(|&(i, c)| c.is_ascii_digit() || c == '.' || ((c == '-' || c == '+') && i == 0))
        .map(|(i, c)| i + c.len_utf8())
        .last()
        .unwrap_or(0);
    s[..end].parse().unwrap_or(f64::NAN)
}

pub fn toggle_class(element: &Element, name: &str, force: bool) -> bool {
    element.class_list().toggle_with_force(name, force).unwrap_or(force)
}

pub fn has_class(element: &Element, name: &str) -> bool {
    element.class_list().contains(name)
}

pub fn has_touchscreen() -> bool {
    window().navigator().max_touch_points() > 0
}

pub fn media_matches(query: &str) -> bool {
    window().match_media(query).ok().flatten().is_some_and(|m| m.matches())
}

pub fn confirm(message: &str) -> bool {
    window().confirm_with_message(message).unwrap_or(false)
}

/// Whether the page was opened with `?debug=...`: then [`debug`] logs to the console.
pub fn debug_enabled() -> bool {
    thread_local! {
        static ENABLED: bool = window()
            .location()
            .search()
            .ok()
            .and_then(|s| web_sys::UrlSearchParams::new_with_str(&s).ok())
            .and_then(|p| p.get("debug"))
            .is_some_and(|v| !v.is_empty());
    }
    ENABLED.with(|e| *e)
}

/// Logs what `f` builds, only with `?debug`.
pub fn debug(f: impl FnOnce() -> String) {
    if debug_enabled() {
        web_sys::console::log_1(&f().into());
    }
}

pub fn console_warn(message: &str) {
    web_sys::console::warn_1(&message.into());
}

pub fn console_error(message: &str) {
    web_sys::console::error_1(&message.into());
}

/// A click listener for async work: clicks while it runs are ignored, and the button has
/// the `async-running` class meanwhile.
pub fn on_async_click<F, Fut>(button: &HtmlButtonElement, f: F)
where
    F: Fn() -> Fut + 'static,
    Fut: Future<Output = ()> + 'static,
{
    const RUNNING_CLASS: &str = "async-running";
    let running = Rc::new(Cell::new(false));
    let target = button.clone();
    on(button, "click", Opts::default(), move |event: Event| {
        if running.get() {
            event.prevent_default();
            return;
        }
        let _ = target.class_list().add_1(RUNNING_CLASS);
        running.set(true);
        let running = running.clone();
        let target = target.clone();
        let work = f();
        spawn(async move {
            work.await;
            running.set(false);
            let _ = target.class_list().remove_1(RUNNING_CLASS);
        });
    });
}

/// A tap on `element` with the touches `predicate` accepts (for example three fingers),
/// that do not move more than 20 pixels together.
pub fn on_touch_click(element: &HtmlElement, predicate: impl Fn(&TouchEvent) -> bool + 'static, callback: impl Fn() + 'static) {
    struct State {
        start: Option<Vec<(f64, f64)>>,
        moving: Option<Listener>,
    }
    let state = Rc::new(RefCell::new(State { start: None, moving: None }));

    fn end(state: &RefCell<State>) {
        let mut state = state.borrow_mut();
        state.start = None;
        if let Some(l) = state.moving.take() {
            l.remove();
        }
    }

    fn touches(event: &TouchEvent) -> Vec<(f64, f64)> {
        let list = event.touches();
        (0..list.length()).filter_map(|i| list.get(i)).map(|t| (f64::from(t.client_x()), f64::from(t.client_y()))).collect()
    }

    {
        let state = state.clone();
        on(element, "touchstart", Opts::default(), move |event: TouchEvent| {
            if state.borrow().start.is_some() {
                end(&state);
            }
            if predicate(&event) {
                event.prevent_default();
                let moved_state = state.clone();
                let moving = listener(&window(), "touchmove", CAPTURE_PASSIVE, move |event: TouchEvent| {
                    let now = touches(&event);
                    let distance = {
                        let s = moved_state.borrow();
                        match &s.start {
                            Some(start) if start.len() == now.len() => {
                                start.iter().zip(&now).map(|((x0, y0), (x1, y1))| ((x1 - x0).powi(2) + (y1 - y0).powi(2)).sqrt()).sum()
                            }
                            _ => f64::NAN,
                        }
                    };
                    if distance.is_nan() || distance > 20.0 {
                        end(&moved_state);
                    }
                });
                let mut s = state.borrow_mut();
                s.start = Some(touches(&event));
                s.moving = Some(moving);
            }
        });
    }
    {
        let state = state.clone();
        let element: Node = element.clone().into();
        on(&window(), "touchend", CAPTURE_ACTIVE, move |event: TouchEvent| {
            let started = state.borrow().start.as_ref().map(Vec::len);
            if let Some(count) = started {
                event.prevent_default();
                if (event.touches().length() as usize) < count {
                    end(&state);
                    let inside = event.target().and_then(|t| t.dyn_into::<Node>().ok()).is_some_and(|t| element.contains(Some(&t)));
                    if inside {
                        callback();
                    }
                }
            }
        });
    }
    on(&window(), "touchcancel", CAPTURE_PASSIVE, move |_: Event| end(&state));
}

pub fn close_drop(drop: &Element) {
    let _ = drop.class_list().remove_1("open");
    if let Some(toggle) = drop.previous_element_sibling() {
        let _ = toggle.set_attribute("aria-expanded", "false");
    }
}

/// A popover opened by the adjacent button, closed by Escape or a click outside it.
pub fn init_drop(drop: &HtmlElement) {
    let toggle: HtmlElement = drop.previous_element_sibling().and_then(|e| e.dyn_into().ok()).expect("Drop without a toggle");
    {
        let (drop, toggle_el) = (drop.clone(), toggle.clone());
        on(&toggle, "click", Opts::default(), move |_: Event| {
            if has_class(&drop, "open") {
                close_drop(&drop);
                return;
            }
            let left = toggle_el.get_bounding_client_rect().left();
            let _ = drop.style().set_property("--drop-left", &format!("{}px", js_num(left)));
            let _ = drop.class_list().add_1("open");
            let _ = toggle_el.set_attribute("aria-expanded", "true");
        });
    }
    for name in ["click", "touchstart", "focusin"] {
        let (drop, toggle) = (drop.clone(), toggle.clone());
        on(&window(), name, CAPTURE_PASSIVE, move |event: Event| {
            let target = event.target().and_then(|t| t.dyn_into::<Node>().ok());
            if has_class(&drop, "open") && !drop.contains(target.as_ref()) && !toggle.contains(target.as_ref()) {
                close_drop(&drop);
            }
        });
    }
    let (drop, toggle) = (drop.clone(), toggle.clone());
    on(&window(), "keydown", Opts::default(), move |event: web_sys::KeyboardEvent| {
        if event.key() == "Escape" && has_class(&drop, "open") {
            event.prevent_default();
            close_drop(&drop);
            let _ = toggle.focus();
        }
    });
}

/// Keeps `element` from scrolling for `delay` ms (typing on the phone keyboard scrolls the
/// focused screen otherwise).
pub fn lock_scroll_temporarily(element: &HtmlElement, delay: i32) {
    struct Lock {
        element: HtmlElement,
        timeout: i32,
        listener: Listener,
    }
    thread_local! {
        static LOCKS: RefCell<Vec<Lock>> = const { RefCell::new(Vec::new()) };
    }
    LOCKS.with(|locks| {
        let mut locks = locks.borrow_mut();
        let index = match locks.iter().position(|l| l.element == *element) {
            Some(i) => {
                clear_timeout(locks[i].timeout);
                i
            }
            None => {
                let (left, top) = (element.scroll_left(), element.scroll_top());
                let target = element.clone();
                let listener = listener(element, "scroll", Opts::default(), move |_: Event| {
                    if target.scroll_left() != left || target.scroll_top() != top {
                        target.set_scroll_left(left);
                        target.set_scroll_top(top);
                    }
                });
                locks.push(Lock { element: element.clone(), timeout: 0, listener });
                locks.len() - 1
            }
        };
        let element = element.clone();
        locks[index].timeout = set_timeout(delay, move || {
            LOCKS.with(|locks| {
                let mut locks = locks.borrow_mut();
                if let Some(i) = locks.iter().position(|l| l.element == element) {
                    locks.remove(i).listener.remove();
                }
            });
        });
    });
}

/// Calls the method `name` of `target` with `args`, when `target` has it.
pub fn call_method(target: &JsValue, name: &str, args: &[JsValue]) -> Result<JsValue, JsValue> {
    let method: Function = Reflect::get(target, &name.into())?.dyn_into()?;
    let array: js_sys::Array = args.iter().collect();
    method.apply(target, &array)
}

/// Lets `promise` settle unobserved: a rejection (a stream cancelled after an abort, a wake
/// lock already released) is not reported as unhandled.
pub fn ignore(promise: &Promise) {
    thread_local! {
        static NOOP: Closure<dyn FnMut(JsValue)> = Closure::new(|_| {});
    }
    NOOP.with(|noop| {
        let _ = promise.catch(noop);
    });
}

/// Awaits `value` when it is a promise.
pub async fn await_if_promise(value: JsValue) -> Result<JsValue, JsValue> {
    match value.dyn_into::<Promise>() {
        Ok(promise) => JsFuture::from(promise).await,
        Err(value) => Ok(value),
    }
}
