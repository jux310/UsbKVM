//! The lock screen: shown when the server answers 401 (a password is set and this browser has
//! no session), or after a while without input ([`crate::idle`]). The password goes to
//! `/kvm/login`, which sets the session cookie, and the page loads again; without a password
//! the idle lock only offers to resume, which loads the page again too. While it shows, other
//! requests wait instead of failing over and over.

use std::cell::Cell;

use usbkvm_api::LoginRequest;
use web_sys::{Event, HtmlButtonElement, HtmlDialogElement, HtmlDivElement, HtmlElement, HtmlInputElement};

use crate::dom::{Opts, body, by_id, on, spawn, toggle_class, window};
use crate::http::{Req, Res, check_ok, fetch, to_json};

thread_local! {
    static LOCKED: Cell<bool> = const { Cell::new(false) };
    /// The idle lock without a password: the button only resumes.
    static RESUME_ONLY: Cell<bool> = const { Cell::new(false) };
}

pub fn is_locked() -> bool {
    LOCKED.with(Cell::get)
}

pub fn show() {
    if LOCKED.with(|l| l.replace(true)) {
        return;
    }
    by_id::<HtmlDialogElement>("settingsDrawer").close();
    let _ = body().set_attribute("data-locked", "1");
    toggle_class(&by_id::<HtmlDivElement>("lockScreen"), "hidden", false);
    if RESUME_ONLY.get() {
        let _ = by_id::<HtmlButtonElement>("unlockButton").focus();
    } else {
        let _ = by_id::<HtmlInputElement>("lockPasswordInput").focus();
    }
}

/// The lock after `idle_for` without input: asks for the password if one is set, otherwise
/// only offers to resume.
pub fn show_idle(password: bool, idle_for: &str) {
    if is_locked() {
        return;
    }
    RESUME_ONLY.set(!password);
    let text = if password {
        format!("Locked after {idle_for} without use. Enter the password to continue")
    } else {
        by_id::<HtmlElement>("lockTitle").set_text_content(Some("UsbKVM is paused"));
        by_id::<HtmlElement>("unlockButton").set_text_content(Some("Resume"));
        format!("The video stopped after {idle_for} without use")
    };
    by_id::<HtmlElement>("lockText").set_text_content(Some(&text));
    toggle_class(&by_id::<HtmlInputElement>("lockPasswordInput"), "hidden", !password);
    toggle_class(&by_id::<HtmlDivElement>("lockError"), "hidden", !password);
    show();
}

/// Ends this browser's session (`/kvm/logout`).
pub async fn end_session() -> Res<()> {
    let response = fetch("/kvm/logout", Req { method: Some("POST"), ..Default::default() }).await?;
    check_ok(&response).await
}

/// Ends this browser's session and shows the lock screen (the page loads again, so nothing
/// keeps streaming behind it).
pub async fn logout() {
    match end_session().await {
        Ok(()) => {
            show();
            let _ = window().location().reload();
        }
        Err(e) => crate::notice::show(&format!("Could not log out: {e}")),
    }
}

pub fn init() {
    let form: HtmlElement = by_id("lockForm");
    on(&form, "submit", Opts::default(), |event: Event| {
        event.prevent_default();
        if RESUME_ONLY.get() {
            let _ = window().location().reload();
        } else {
            spawn(unlock());
        }
    });
}

async fn unlock() {
    let input: HtmlInputElement = by_id("lockPasswordInput");
    let button: HtmlButtonElement = by_id("unlockButton");
    let error: HtmlDivElement = by_id("lockError");
    if input.value().is_empty() {
        let _ = input.focus();
        return;
    }
    button.set_disabled(true);
    let request = Req { method: Some("POST"), json: Some(to_json(&LoginRequest { password: input.value() })), ..Default::default() };
    let message = match fetch("/kvm/login", request).await {
        Ok(response) if response.ok() => {
            let _ = window().location().reload();
            return;
        }
        Ok(response) if response.status() == 403 => "Wrong password".to_owned(),
        Ok(response) => check_ok(&response).await.err().unwrap_or_default(),
        Err(e) => e,
    };
    error.set_text_content(Some(&message));
    button.set_disabled(false);
    input.select();
}
