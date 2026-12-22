//! Saved UI settings: in `localStorage` and in the URL hash (a link with a hash opens with
//! those settings). Values are whatever JSON the controls stored, so they are checked on read.

use std::cell::RefCell;
use std::ops::RangeInclusive;
use std::rc::Rc;

use serde_json::{Map, Value};
use web_sys::{Event, HtmlButtonElement, HtmlElement, HtmlInputElement, HtmlSelectElement};

use crate::dom::{Opts, on, toggle_class, window};

const STORAGE_KEY: &str = "settings";

thread_local! {
    static SETTINGS: RefCell<Map<String, Value>> = RefCell::new(load());
}

fn load() -> Map<String, Value> {
    let hash = window().location().hash().unwrap_or_default();
    if hash.is_empty() { parse_storage() } else { parse_hash(&hash) }
}

/// Settings from a URL hash; anything else than a JSON object (or a malformed hash) is none.
pub fn parse_hash(hash: &str) -> Map<String, Value> {
    let hash = hash.strip_prefix('#').unwrap_or(hash);
    let Ok(decoded) = js_sys::decode_uri_component(hash) else {
        return Map::new();
    };
    let decoded = String::from(decoded);
    if !decoded.starts_with('{') {
        return Map::new();
    }
    parse_object(&decoded)
}

fn parse_object(json: &str) -> Map<String, Value> {
    match serde_json::from_str(json) {
        Ok(Value::Object(map)) => map,
        _ => Map::new(),
    }
}

fn parse_storage() -> Map<String, Value> {
    let json = window().local_storage().ok().flatten().and_then(|s| s.get_item(STORAGE_KEY).ok().flatten());
    match json {
        Some(json) if json.starts_with('{') => parse_object(&json),
        _ => Map::new(),
    }
}

/// The hash for `settings`: URI-encoded JSON with the JSON punctuation left readable.
fn hashify(settings: &Map<String, Value>) -> String {
    let json = serde_json::to_string(settings).unwrap_or_default();
    let encoded = String::from(js_sys::encode_uri_component(&json));
    format!("#{}", encoded.replace("%7B", "{").replace("%7D", "}").replace("%22", "\"").replace("%3A", ":").replace("%2C", ","))
}

pub fn get(key: &str) -> Option<Value> {
    SETTINGS.with(|s| s.borrow().get(key).cloned())
}

pub fn get_bool(key: &str) -> Option<bool> {
    get(key).and_then(|v| v.as_bool())
}

pub fn get_str(key: &str) -> Option<String> {
    get(key).and_then(|v| v.as_str().map(str::to_owned))
}

pub fn get_num(key: &str) -> Option<f64> {
    get(key).and_then(|v| v.as_f64())
}

pub fn set(key: &str, value: Value) {
    let hash = SETTINGS.with(|s| {
        let mut settings = s.borrow_mut();
        settings.insert(key.to_owned(), value);
        if let Some(storage) = window().local_storage().ok().flatten() {
            let _ = storage.set_item(STORAGE_KEY, &serde_json::to_string(&*settings).unwrap_or_default());
        }
        hashify(&settings)
    });
    if let Ok(history) = window().history() {
        let _ = history.replace_state_with_url(&wasm_bindgen::JsValue::UNDEFINED, "", Some(&hash));
    }
}

/// A number as JSON: integers without a fraction.
pub fn number(n: f64) -> Value {
    if n.fract() == 0.0 && n.abs() < 9e15 { Value::from(n as i64) } else { serde_json::Number::from_f64(n).map_or(Value::Null, Value::Number) }
}

/// Saves the checkbox; a saved value is applied (and `on_change` called) at once.
pub fn link_checkbox(key: &'static str, checkbox: &HtmlInputElement, on_change: impl Fn(bool) + 'static) {
    let on_change = Rc::new(on_change);
    {
        let (checkbox_el, on_change) = (checkbox.clone(), on_change.clone());
        on(checkbox, "change", Opts::default(), move |_: Event| {
            on_change(checkbox_el.checked());
            set(key, Value::Bool(checkbox_el.checked()));
        });
    }
    if let Some(checked) = get_bool(key)
        && checkbox.checked() != checked
    {
        checkbox.set_checked(checked);
        on_change(checked);
    }
}

/// The whole number within `range` nearest to one typed or saved: a number field's `min`,
/// `max` and `step` do not limit what is typed, and the server refuses others.
fn nearest(n: f64, range: &RangeInclusive<u8>) -> Option<u8> {
    (!n.is_nan()).then(|| n.round().clamp(f64::from(*range.start()), f64::from(*range.end())) as u8)
}

/// Saves the number field, corrected to a whole number within `range`; a saved value is
/// applied (and `on_change` called) at once.
pub fn link_number(key: &'static str, input: &HtmlInputElement, range: RangeInclusive<u8>, on_change: impl Fn(u8) + 'static) {
    let field = input.clone();
    let apply = move |n: f64| {
        let n = nearest(n, &range)?;
        field.set_value(&n.to_string());
        on_change(n);
        Some(n)
    };
    if let Some(n) = get_num(key) {
        apply(n);
    }
    let field = input.clone();
    on(input, "change", Opts::default(), move |_: Event| {
        if let Some(n) = field.value().parse().ok().and_then(&apply) {
            set(key, n.into());
        }
    });
}

/// Saves the selection; a saved value is applied (and `on_change` called) at once.
pub fn link_select(key: &'static str, select: &HtmlSelectElement, on_change: impl Fn(String) + 'static) {
    let on_change = Rc::new(on_change);
    {
        let (select_el, on_change) = (select.clone(), on_change.clone());
        on(select, "change", Opts::default(), move |_: Event| {
            let value = select_el.value();
            on_change(value.clone());
            set(key, Value::String(value));
        });
    }
    // A saved value that is no longer an option (such as a removed layout) is ignored.
    if let Some(value) = get_str(key) {
        let options = select.options();
        let offered = (0..options.length())
            .filter_map(|i| options.item(i))
            .filter_map(|o| wasm_bindgen::JsCast::dyn_into::<web_sys::HtmlOptionElement>(o).ok())
            .any(|o| o.value() == value);
        if offered {
            select.set_value(&value);
            on_change(value);
        }
    }
}

/// A button that shows or hides `target` (by the class `class_name`) and saves which.
pub fn link_visibility_toggle(
    key: &'static str,
    button: &HtmlButtonElement,
    target: &HtmlElement,
    class_name: &'static str,
    on_click: impl Fn(bool) + 'static,
) {
    let target_el = target.clone();
    on(button, "click", Opts::default(), move |_: Event| {
        let visible = !target_el.class_list().toggle(class_name).unwrap_or(false);
        on_click(visible);
        set(key, Value::Bool(visible));
    });
    if let Some(visible) = get_bool(key) {
        toggle_class(target, class_name, !visible);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn numbers_are_corrected_to_the_range() {
        assert_eq!([500.0, 100.0, 50.6, 0.4, -3.0].map(|n| nearest(n, &(1..=100))), [100, 100, 51, 1, 1].map(Some));
        assert_eq!(nearest(f64::INFINITY, &(1..=100)), Some(100));
        assert_eq!(nearest(f64::NAN, &(1..=100)), None);
    }
}
