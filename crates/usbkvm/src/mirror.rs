//! Keeps the host's main screen on UsbKVM.
//!
//! Windows shows a display it has not seen before as an extension of the desktop: UsbKVM then
//! gets an empty desktop (black at the lock screen) and its absolute mouse lands on the main
//! display. While the host's DisplayLink driver is Windows'
//! ([`crate::backend::HostDriver::is_windows`]), the daemon checks once per connection (and
//! again when the display comes back on or changes size) whether the pointer it moves shows up
//! on its own screen. If it does not, it switches Windows to Duplicate with
//! the keyboard ([`SWITCH`]): Win+P opens the Project menu (PC screen only, Duplicate, Extend,
//! Second screen only), Home goes to its first entry whatever the current mode, Down to
//! Duplicate, Enter picks it and Esc closes the menu. Windows keeps the choice for that set of
//! displays, so each PC needs it once.
//!
//! An extended desktop's lock screen leaves UsbKVM's frame all black. There Win+P does nothing
//! until the curtain (the clock) is up, so the switch starts with Ctrl twice ([`WAKE`]): the
//! first wakes a display that power saving turned off, the second lifts the curtain to the
//! sign-in screen, where the Project menu works the same. On a black frame the switch is tried
//! once per connection, not three times: if the menu did not open, Enter would reach the
//! password box, and a sign-in lockout policy counts failed attempts. The check also waits
//! until the screen has been still for a second: on a moving screen (a screen saver, a video)
//! changes near the probe points say nothing about the cursor. And it stays out of the way of
//! others: it is put off while an agent's batch runs or a key or button is held, which would
//! drag things to the probe points or change the keys of the switch.

use std::sync::Arc;
use std::time::{Duration, Instant};

use crate::agent::keys;
use crate::app::App;
use crate::backend::{Rect, UdcState};
use crate::content::is_black;
use crate::hid::{KeyScan, PointerEvent, buttons};
use crate::logger;

/// How long the check waits; tests shorten them.
#[derive(Clone, Copy, Debug)]
pub struct Timing {
    /// Between looks at the USB state.
    pub tick: Duration,
    /// From the display enabled (or resized) to the first check: Windows settles its layout.
    pub settle: Duration,
    /// From a switch to the next check.
    pub after_switch: Duration,
    /// From a pointer move to looking for it on the screen.
    pub pointer: Duration,
    /// Between the keys of the switch (the Project menu takes a moment to open).
    pub key_gap: Duration,
    /// How long the screen must not have changed before a probe.
    pub quiet: Duration,
}

impl Default for Timing {
    fn default() -> Self {
        Timing {
            tick: Duration::from_secs(1),
            settle: Duration::from_secs(8),
            after_switch: Duration::from_secs(8),
            pointer: Duration::from_millis(400),
            key_gap: Duration::from_millis(400),
            quiet: Duration::from_secs(1),
        }
    }
}

/// Switches per connection before giving up (the menu may be blocked by a policy, say).
const MAX_SWITCHES: u32 = 3;

/// Probes per check (from the display on at a size) that tell nothing (the screen redrew much more than a cursor) before
/// giving up.
const MAX_UNCLEAR: u32 = 10;

/// A probe tells nothing when what changed covers more than this share of the screen (a screen
/// saver ending at the move, say).
const UNCLEAR_SHARE: f64 = 0.25;

/// How long each chord of the switch is held, like an agent's key press.
const KEY_HOLD_MS: u8 = 30;

/// The keys of the switch, in order, each with the wait after it in [`Timing::key_gap`]s (the
/// Project menu takes a moment to open).
const SWITCH: [(&str, u32); 5] = [("win+p", 3), ("home", 1), ("down", 1), ("enter", 1), ("esc", 1)];

/// Before the switch on a black frame: the display wakes and the lock screen's curtain lifts in
/// their own time. The long gap also keeps the two presses from reading as a double Ctrl, which
/// some tools bind (PowerToys' Find My Mouse, say).
const WAKE: [(&str, u32); 2] = [("ctrl", 4), ("ctrl", 4)];

/// Runs the check for as long as the daemon runs.
pub async fn supervise(app: Arc<App>, timing: Timing) {
    let mut session: Option<Session> = None;
    loop {
        tokio::time::sleep(timing.tick).await;
        if !connected(&app) {
            session = None;
            continue;
        }
        let s = session.get_or_insert_with(|| Session::new(timing.settle));
        // The screen is published only when someone asks, and with no viewer nobody else does.
        app.flush_frame().await;
        // The display off (a switch turns it off and on), or a new size: check again once
        // Windows settled, with the switches this connection already made.
        let size = shown_size(&app);
        if s.size != size {
            s.size = size;
            s.done = false;
            s.unclear = 0;
            s.next = Instant::now() + timing.settle;
        }
        if size.is_none() || s.done || Instant::now() < s.next || !quiet(&app, timing.quiet) {
            continue;
        }
        // Not between the steps of an agent's batch. Looked at again at the next tick instead of
        // waiting: a batch takes up to a minute, and the screen may be another one after it.
        let Ok(_batch) = app.agent_lock.try_lock() else { continue };
        if app.hid.try_held().is_none_or(|held| !held.is_empty()) {
            continue;
        }
        let black = frame_black(&app).await;
        let probed = probe(&app, timing).await;
        if probed == Probe::Shown {
            if s.switches > 0 {
                println!("Display: UsbKVM shows the host's main screen (Duplicate)");
            }
            s.done = true;
        } else if probed == Probe::Unclear {
            s.unclear += 1;
            s.done = s.unclear == MAX_UNCLEAR;
            s.next = Instant::now() + timing.after_switch;
        } else if s.switches == MAX_SWITCHES || (black && s.switches > 0) {
            logger::error(&format!(
                "Display: the host's main screen is still not on UsbKVM after {} switches to Duplicate; giving up until the next connection",
                s.switches
            ));
            s.done = true;
        } else {
            s.switches += 1;
            println!(
                "Display: the pointer does not show on UsbKVM (Windows extends its desktop{}); switching Windows to Duplicate",
                if black { ", lock screen" } else { "" }
            );
            switch_to_duplicate(&app, timing, black).await;
            s.next = Instant::now() + timing.after_switch;
        }
    }
}

/// One USB connection to Windows' driver. A switch is counted for the whole connection, so
/// that the display going off and on does not allow more.
struct Session {
    /// What the last tick saw ([`shown_size`]).
    size: Option<(u32, u32)>,
    next: Instant,
    switches: u32,
    unclear: u32,
    done: bool,
}

impl Session {
    fn new(settle: Duration) -> Self {
        Session { size: None, next: Instant::now() + settle, switches: 0, unclear: 0, done: false }
    }
}

/// The host is connected through Windows' DisplayLink driver.
fn connected(app: &App) -> bool {
    app.usb.udc_state().is_ok_and(|s| s == UdcState::Configured) && app.usb.host_driver().is_windows()
}

/// The screen's size while the display is on and the absolute mouse is the one the host sees.
fn shown_size(app: &App) -> Option<(u32, u32)> {
    let size = app.screen.size();
    (app.usb.display_enabled() && app.hid.absolute_mouse_active() && size.0 > 0).then_some(size)
}

/// The screen has not changed for `quiet`.
fn quiet(app: &App, quiet: Duration) -> bool {
    let latest = app.screen.change_since(app.screen.seq().wrapping_sub(1), None);
    !latest.changed || latest.last_change.elapsed() >= quiet
}

async fn frame_black(app: &App) -> bool {
    let screen = app.screen.clone();
    let look = move || {
        let mut black = true;
        screen.with_frame(&mut |pixels, _, _, _| black = is_black(pixels));
        black
    };
    // Off the async threads: the publisher may hold the frame lock.
    tokio::task::spawn_blocking(look).await.expect("frame check panicked")
}

/// What a probe saw.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Probe {
    /// The screen changed around both points: the cursor shows on UsbKVM.
    Shown,
    /// Not around one of them: the pointer is on another display.
    Hidden,
    /// Much more changed than a cursor would change.
    Unclear,
}

/// Moves the pointer to two points of the desktop's area and tells whether the screen changed
/// around each (the host draws its cursor there only when UsbKVM shows the main screen). It
/// starts with the point the pointer is not at: a move to where it already is changes nothing.
pub async fn probe(app: &App, timing: Timing) -> Probe {
    let area = app.hid.content_area().await;
    let mut points = [(area.x + area.width / 4, area.y + area.height / 4), (area.x + area.width * 3 / 4, area.y + area.height * 3 / 4)];
    if app.hid.pointer_at((points[0].0 as i16, points[0].1 as i16)).await {
        points.reverse();
    }
    let (width, height) = app.screen.size();
    let mut result = Probe::Shown;
    for (x, y) in points {
        app.flush_frame().await;
        let before = app.screen.seq();
        let event = PointerEvent::new(buttons::NONE, buttons::NONE, Some((x as i16, y as i16)), 0, 0);
        if !app.hid.send_absolute_mouse(&[event], false, false).await.sent() {
            return Probe::Unclear;
        }
        tokio::time::sleep(timing.pointer).await;
        app.flush_frame().await;
        let changed: u64 = match app.screen.changed_rects_since(before) {
            Some(rects) => rects.iter().map(|r| r.width as u64 * r.height as u64).sum(),
            None => u64::MAX,
        };
        // Around the hotspot: the arrow hangs right and down from it.
        let around = Rect { x: x.saturating_sub(16), y: y.saturating_sub(16), width: 64, height: 64 };
        if changed as f64 > UNCLEAR_SHARE * width as f64 * height as f64 {
            result = Probe::Unclear;
        } else if result == Probe::Shown && !app.screen.change_since(before, Some(around)).changed {
            result = Probe::Hidden;
        }
    }
    result
}

/// Win+P, Home, Down, Enter, Esc ([`SWITCH`]), after Ctrl twice ([`WAKE`]) when `wake`.
pub async fn switch_to_duplicate(app: &App, timing: Timing, wake: bool) {
    let wake = if wake { &WAKE[..] } else { &[] };
    for &(chord, gaps) in wake.iter().chain(&SWITCH) {
        let usages = keys::parse_chord(chord).expect("the switch's chords are valid");
        let down = usages.iter().map(|&u| KeyScan::new(u, true));
        let up = usages.iter().rev().enumerate().map(|(i, &u)| KeyScan::with_delay(u, false, if i == 0 { KEY_HOLD_MS } else { 0 }));
        let scans: Vec<KeyScan> = down.chain(up).collect();
        if !app.hid.send_keyboard(&scans, false).await {
            logger::error(&format!("Display: could not send {chord} for the switch to Duplicate"));
            return;
        }
        tokio::time::sleep(timing.key_gap * gaps).await;
    }
}
