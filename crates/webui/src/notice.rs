//! One status line over the screen for errors and hints that would otherwise only reach the
//! console. The same message shown again restarts its timer instead of stacking.

use std::cell::RefCell;
use std::collections::HashMap;

use wasm_bindgen::JsCast;
use web_sys::{Event, HtmlElement};

use crate::dom::{Opts, clear_timeout, console_warn, document, on, set_timeout};

const NOTICE_MS: i32 = 6000;

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Error,
    Info,
}

thread_local! {
    static SHOWN: RefCell<HashMap<String, (HtmlElement, i32)>> = RefCell::new(HashMap::new());
}

pub fn show(message: &str) {
    show_kind(message, Kind::Error);
}

pub fn info(message: &str) {
    show_kind(message, Kind::Info);
}

pub fn show_kind(message: &str, kind: Kind) {
    let Some(area) = document().get_element_by_id("noticeArea") else {
        console_warn(message);
        return;
    };
    let restarted = SHOWN.with(|shown| {
        let mut shown = shown.borrow_mut();
        if let Some((_, timer)) = shown.get_mut(message) {
            clear_timeout(*timer);
            *timer = expire(message);
            true
        } else {
            false
        }
    });
    if restarted {
        return;
    }
    let element: HtmlElement = document().create_element("div").expect("div").unchecked_into();
    element.set_class_name(if kind == Kind::Error { "notice notice-error" } else { "notice notice-info" });
    element.set_text_content(Some(message));
    let owned = message.to_owned();
    on(&element, "click", Opts::default(), move |_: Event| remove(&owned));
    let _ = area.append_child(&element);
    let timer = expire(message);
    SHOWN.with(|shown| shown.borrow_mut().insert(message.to_owned(), (element, timer)));
}

fn expire(message: &str) -> i32 {
    let owned = message.to_owned();
    set_timeout(NOTICE_MS, move || remove(&owned))
}

fn remove(message: &str) {
    if let Some((element, timer)) = SHOWN.with(|shown| shown.borrow_mut().remove(message)) {
        clear_timeout(timer);
        element.remove();
    }
}
