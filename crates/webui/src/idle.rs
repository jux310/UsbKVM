//! Locks the viewer after a while without input on the page (Settings > General, 15 minutes
//! by default, or never): the screen stream stops, so a page nobody uses streams nothing.
//! Without a password the lock screen only offers to resume. With one it asks for it, and
//! once no tab of this browser has had input for that long the session ends too, so loading
//! the page again does not get past it.

use std::cell::{Cell, RefCell};
use std::rc::Rc;

use js_sys::Date;
use web_sys::{Event, HtmlSelectElement};

use crate::dom::{CAPTURE_PASSIVE, Opts, clear_timeout, console_error, document, ends_within, on, set_timeout, spawn, window};
use crate::input_queue::LocalFuture;
use crate::settings;

/// `localStorage`: the time of the last input in any tab of this browser (ms since the epoch).
const SHARED_KEY: &str = "lastActivity";
/// How often a tab records its input there.
const SHARE_EVERY_MS: f64 = 5000.0;
const DEFAULT_SECS: u32 = 900;
/// The lock screen waits this long for what runs before it: a request hangs while the network
/// is gone, and the last image would stay visible.
const BEFORE_LOCK_MS: i32 = 2000;
/// The session then ends this much later at most: releasing the keys may still need it.
const BEFORE_LOGOUT_MS: i32 = 10_000;

type Hook = Rc<dyn Fn() -> LocalFuture<()>>;

thread_local! {
    static TIMEOUT_SECS: Cell<u32> = const { Cell::new(DEFAULT_SECS) };
    static LAST_INPUT: Cell<f64> = const { Cell::new(0.0) };
    static SHARED_AT: Cell<f64> = const { Cell::new(0.0) };
    static TIMER: Cell<i32> = const { Cell::new(0) };
    static PASSWORD_SET: Cell<bool> = const { Cell::new(false) };
    static BEFORE_LOCK: RefCell<Option<Hook>> = const { RefCell::new(None) };
    static ON_LOCK: RefCell<Option<Rc<dyn Fn()>>> = const { RefCell::new(None) };
}

/// The select's value: seconds, `0` for never.
pub fn parse_timeout(value: &str) -> u32 {
    value.parse().unwrap_or(DEFAULT_SECS)
}

/// "15 minutes", "1 hour", "6 seconds".
pub fn describe(secs: u32) -> String {
    let (n, unit) = if secs >= 3600 && secs.is_multiple_of(3600) {
        (secs / 3600, "hour")
    } else if secs >= 60 && secs.is_multiple_of(60) {
        (secs / 60, "minute")
    } else {
        (secs, "second")
    };
    format!("{n} {unit}{}", if n == 1 { "" } else { "s" })
}

/// Milliseconds left before the lock, `None` when it never comes.
pub fn remaining_ms(now: f64, last_input: f64, timeout_secs: u32) -> Option<f64> {
    (timeout_secs > 0).then(|| (last_input + f64::from(timeout_secs) * 1000.0 - now).max(0.0))
}

/// Whether the server asks for a password (from `/kvm/info`).
pub fn set_password(set: bool) {
    PASSWORD_SET.set(set);
}

/// Starts counting. `before_lock` runs first (releasing held keys and buttons), but not for
/// long ([`BEFORE_LOCK_MS`]), then the lock screen shows and `on_lock` stops the stream.
pub fn init(select: &HtmlSelectElement, before_lock: impl Fn() -> LocalFuture<()> + 'static, on_lock: impl Fn() + 'static) {
    BEFORE_LOCK.set(Some(Rc::new(before_lock)));
    ON_LOCK.set(Some(Rc::new(on_lock)));
    record_input();
    TIMEOUT_SECS.set(parse_timeout(&select.value()));
    settings::link_select("idleLock", select, |value| {
        TIMEOUT_SECS.set(parse_timeout(&value));
        schedule();
    });
    for name in ["keydown", "pointerdown", "pointermove", "wheel", "touchstart", "input"] {
        on(&window(), name, CAPTURE_PASSIVE, |_: Event| record_input());
    }
    // Timers of a hidden tab run late: check as soon as it shows again.
    on(&document(), "visibilitychange", Opts::default(), |_: Event| schedule());
    schedule();
}

/// The page is in use: it got input, or still types a text.
pub fn record_input() {
    let now = Date::now();
    LAST_INPUT.set(now);
    if now - SHARED_AT.get() >= SHARE_EVERY_MS {
        SHARED_AT.set(now);
        if let Some(storage) = window().local_storage().ok().flatten() {
            let _ = storage.set_item(SHARED_KEY, &now.to_string());
        }
    }
}

/// The last input in any tab of this browser.
fn last_shared_input() -> f64 {
    let stored = window().local_storage().ok().flatten().and_then(|s| s.get_item(SHARED_KEY).ok().flatten()).and_then(|v| v.parse().ok());
    stored.unwrap_or(0.0f64).max(LAST_INPUT.get())
}

fn schedule() {
    clear_timeout(TIMER.replace(0));
    if crate::lock::is_locked() {
        return;
    }
    match remaining_ms(Date::now(), LAST_INPUT.get(), TIMEOUT_SECS.get()) {
        None => {}
        Some(ms) if ms <= 0.0 => spawn(lock()),
        // At most a minute at a time: setTimeout takes 32-bit milliseconds.
        Some(ms) => TIMER.set(set_timeout(ms.min(60_000.0) as i32 + 1, schedule)),
    }
}

async fn lock() {
    let secs = TIMEOUT_SECS.get();
    let hook = BEFORE_LOCK.with_borrow(Clone::clone);
    let mut unfinished = hook.map(|hook| hook());
    if let Some(work) = &mut unfinished
        && ends_within(work, BEFORE_LOCK_MS).await
    {
        unfinished = None;
    }
    let password = PASSWORD_SET.get();
    crate::lock::show_idle(password, &describe(secs));
    if let Some(on_lock) = ON_LOCK.with_borrow(Clone::clone) {
        on_lock();
    }
    if password && let Some(work) = &mut unfinished {
        ends_within(work, BEFORE_LOGOUT_MS).await;
    }
    if password
        && Date::now() - last_shared_input() >= f64::from(secs) * 1000.0
        && let Err(e) = crate::lock::end_session().await
    {
        console_error(&format!("Could not end the session: {e}"));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn describes_timeouts() {
        assert_eq!(describe(900), "15 minutes");
        assert_eq!(describe(60), "1 minute");
        assert_eq!(describe(3600), "1 hour");
        assert_eq!(describe(7200), "2 hours");
        assert_eq!(describe(5400), "90 minutes");
        assert_eq!(describe(6), "6 seconds");
    }

    #[test]
    fn parses_timeouts() {
        assert_eq!(parse_timeout("300"), 300);
        assert_eq!(parse_timeout("0"), 0);
        assert_eq!(parse_timeout(""), DEFAULT_SECS);
    }

    #[test]
    fn counts_down_from_the_last_input() {
        assert_eq!(remaining_ms(10_000.0, 4_000.0, 10), Some(4_000.0));
        assert_eq!(remaining_ms(20_000.0, 4_000.0, 10), Some(0.0));
        assert_eq!(remaining_ms(20_000.0, 4_000.0, 0), None);
    }
}
