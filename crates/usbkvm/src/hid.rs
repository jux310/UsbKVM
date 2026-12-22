//! Keyboard and mouse input to the host: the HID report state and the reports sent.
//!
//! The server keeps the report state (keys held, buttons, absolute position) and builds the
//! reports; [`HidDevice`] only opens the device nodes and writes bytes.

use std::sync::Arc;
use std::time::{Duration, Instant};

use tokio::sync::{Mutex, OwnedMutexGuard};

use crate::backend::{HidDevice, HidFunction, HidWriter, Rect, Screen, Usb};
use crate::logger;

/// One key press or release (`KeyScan`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct KeyScan {
    /// HID keyboard usage (0xE0 to 0xE7 are the modifiers).
    pub usage: u8,
    pub down: bool,
    /// Milliseconds to wait before this scan.
    pub delay: u8,
}

impl KeyScan {
    pub fn new(usage: u8, down: bool) -> Self {
        Self { usage, down, delay: 0 }
    }

    pub fn with_delay(usage: u8, down: bool, delay: u8) -> Self {
        Self { usage, down, delay }
    }

    fn modifier(&self) -> Option<u8> {
        (0xE0..=0xE7).contains(&self.usage).then(|| 1 << (self.usage - 0xE0))
    }
}

/// Pointer buttons as the APIs name them (`PointerButtons`).
pub mod buttons {
    pub const NONE: u8 = 0;
    pub const LEFT: u8 = 1;
    pub const MIDDLE: u8 = 2;
    pub const RIGHT: u8 = 4;
    pub const ALL: u8 = LEFT | MIDDLE | RIGHT;
}

/// One pointer event (`PointerEvent`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PointerEvent {
    /// `buttons::*` pressed by this event.
    pub down: u8,
    /// `buttons::*` released by this event.
    pub up: u8,
    /// Absolute mouse: screen pixels. Boot mouse: relative movement.
    pub position: Option<(i16, i16)>,
    pub wheel: i8,
    /// Milliseconds to wait before this event.
    pub delay: u8,
}

impl PointerEvent {
    pub fn new(down: u8, up: u8, position: Option<(i16, i16)>, wheel: i8, delay: u8) -> Self {
        Self { down, up, position, wheel, delay }
    }
}

/// API buttons to HID buttons (left 1, right 2, middle 4).
fn to_hid_buttons(b: u8) -> u8 {
    (if b & buttons::LEFT != 0 { 1 } else { 0 }) | (if b & buttons::MIDDLE != 0 { 4 } else { 0 }) | (if b & buttons::RIGHT != 0 { 2 } else { 0 })
}

/// Boot keyboard report: modifiers, reserved, 6 key slots.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct KeyboardReport(pub [u8; 8]);

impl KeyboardReport {
    fn add_modifiers(mut self, m: u8) -> Self {
        self.0[0] |= m;
        self
    }

    fn remove_modifiers(mut self, m: u8) -> Self {
        self.0[0] &= !m;
        self
    }

    /// Err when the six slots are taken.
    fn add_key(mut self, key: u8) -> Result<Self, ()> {
        for i in 2..8 {
            if self.0[i] == key {
                return Ok(self);
            } else if self.0[i] == 0 {
                self.0[i] = key;
                return Ok(self);
            }
        }
        Err(())
    }

    fn remove_key(mut self, key: u8) -> Self {
        for i in 2..8 {
            let k = self.0[i];
            if k == 0 {
                break;
            } else if k == key {
                for j in i + 1..8 {
                    self.0[j - 1] = self.0[j];
                }
                self.0[7] = 0;
                break;
            }
        }
        self
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct BootMouseReport {
    buttons: u8,
    x: i8,
    y: i8,
    wheel: i8,
}

impl BootMouseReport {
    fn bytes(&self) -> [u8; 4] {
        [self.buttons, self.x as u8, self.y as u8, self.wheel as u8]
    }
}

/// Composite mouse report 1. The id is part of the state: the initial report has id 0, so
/// the first event always differs from it and is written.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct AbsoluteMouseReport {
    id: u8,
    buttons: u8,
    x: i16,
    y: i16,
}

const ABSOLUTE_REPORT_ID: u8 = 1;
const WHEEL_REPORT_ID: u8 = 2;

impl AbsoluteMouseReport {
    fn remove_all_buttons(self) -> Self {
        Self { id: ABSOLUTE_REPORT_ID, buttons: 0, ..self }
    }

    fn bytes(&self) -> [u8; 6] {
        let x = self.x.to_le_bytes();
        let y = self.y.to_le_bytes();
        [self.id, self.buttons, x[0], x[1], y[0], y[1]]
    }
}

/// Bytes of [`HidController::freeze`]: keyboard (8), boot mouse (4) and absolute mouse (6)
/// reports, and the stale flag.
pub const HELD_LEN: usize = 19;

#[derive(Default)]
pub struct HidState {
    keyboard: KeyboardReport,
    boot_mouse: BootMouseReport,
    absolute: AbsoluteMouseReport,
}

impl HidState {
    /// A key or a button is held.
    pub fn holds_input(&self) -> bool {
        self.keyboard != KeyboardReport::default() || self.absolute.buttons | self.boot_mouse.buttons != 0
    }
}

/// The report state, locked for a batch.
type StateGuard = OwnedMutexGuard<HidState>;

/// Serializes keyboard and mouse batches (`_hidLock`) and keeps the report state.
pub struct HidController {
    device: Arc<dyn HidDevice>,
    usb: Arc<dyn Usb>,
    /// Also locked while a report is written ([`write`]).
    state: Arc<Mutex<HidState>>,
    /// `--allow-replug`: an explicit mouse type change may switch the mouse function.
    allow_replug: bool,
    /// A report did not get through because the host suspended USB, reset the bus or is gone:
    /// it may hold a press whose release never arrived, or have forgotten one the state still
    /// has, so everything is released when it takes reports again.
    stale: std::sync::atomic::AtomicBool,
    content: Arc<Content>,
}

/// Finds the desktop's area of the screen ([`HidController::content_area`]).
struct Content {
    screen: Arc<dyn Screen>,
    last: std::sync::Mutex<Option<ContentArea>>,
}

/// A content area found in the frame of `seq` and `size`.
struct ContentArea {
    seq: u32,
    size: (u32, u32),
    rect: Rect,
    /// When the frame was last known to be this one.
    at: Instant,
    /// A blocking thread is looking at a newer frame.
    refreshing: bool,
}

/// How long a found content area is used for a changed frame before the frame is looked at
/// again (the scan reads the bars' pixels, and pointer moves come many times a second).
const CONTENT_RECHECK: Duration = Duration::from_millis(250);

/// How old a content area may be to be used while the changed frame is looked at.
const CONTENT_MAX_AGE: Duration = Duration::from_secs(1);

impl Content {
    /// Looks at the frame. Takes the frame lock, which the publisher holds while it waits for
    /// a frame sync: only from a blocking thread.
    fn scan(&self) -> Rect {
        let mut rect = Rect { x: 0, y: 0, width: 0, height: 0 };
        self.screen.with_frame(&mut |pixels, width, height, seq| {
            rect = crate::content::content_rect(pixels, width, height);
            // Stored under the frame lock, so scans store in the order of their frames.
            let found = ContentArea { seq, size: (width, height), rect, at: Instant::now(), refreshing: false };
            let previous = self.last.lock().unwrap_or_else(|e| e.into_inner()).replace(found);
            if previous.is_none_or(|c| c.rect != rect) {
                logger::debug(|| format!("Desktop area on the screen: {}x{} at {},{}", rect.width, rect.height, rect.x, rect.y));
            }
        });
        rect
    }
}

/// Outcome of a mouse batch.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PointerResult {
    /// Sent, or nothing to send to (no device node and no display either).
    Sent,
    /// The device rejected a report or could not be opened.
    Failed,
    /// The batch needs the other mouse function, and switching would re-plug the device: only
    /// an explicit change with `--allow-replug` may. Nothing was sent.
    SwitchRefused,
}

impl PointerResult {
    pub fn sent(self) -> bool {
        self == PointerResult::Sent
    }
}

/// Keys and buttons the host sees held now.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Held {
    /// HID usages, modifiers (0xE0 to 0xE7) first.
    pub keys: Vec<u8>,
    /// `buttons::*`.
    pub buttons: u8,
}

impl Held {
    pub fn is_empty(&self) -> bool {
        self.keys.is_empty() && self.buttons == 0
    }
}

enum BatchError {
    Io(std::io::Error),
    NoKeySlot,
}

impl From<std::io::Error> for BatchError {
    fn from(e: std::io::Error) -> Self {
        Self::Io(e)
    }
}

async fn blocking<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> T {
    tokio::task::spawn_blocking(f).await.expect("HID task panicked")
}

async fn open(device: &Arc<dyn HidDevice>, function: HidFunction, may_switch: bool) -> std::io::Result<Option<Box<dyn HidWriter>>> {
    let device = device.clone();
    blocking(move || device.open(function, may_switch)).await
}

/// API buttons from HID buttons.
fn from_hid_buttons(b: u8) -> u8 {
    (if b & 1 != 0 { buttons::LEFT } else { 0 }) | (if b & 4 != 0 { buttons::MIDDLE } else { 0 }) | (if b & 2 != 0 { buttons::RIGHT } else { 0 })
}

/// Writes a report and, once the device took it, updates the state with `sent`. The write goes
/// on when its batch is dropped (an agent that leaves), so its thread holds the state until it
/// ends, at most the second a report may take: the release that follows must not overtake it,
/// or what it pressed stays held, and has to know what it pressed.
async fn write(
    mut state: StateGuard,
    mut writer: Box<dyn HidWriter>,
    report: Vec<u8>,
    sent: impl FnOnce(&mut HidState) + Send + 'static,
) -> (StateGuard, Box<dyn HidWriter>, std::io::Result<()>) {
    blocking(move || {
        let result = writer.write_report(&report);
        if result.is_ok() {
            sent(&mut state);
        }
        (state, writer, result)
    })
    .await
}

async fn delay(ms: u8) {
    if ms > 0 {
        tokio::time::sleep(Duration::from_millis(ms as u64)).await;
    }
}

fn log_batch_error(what: &str, error: &BatchError) {
    match error {
        BatchError::Io(e) if logger::is_io_error_ignored(e) => {}
        BatchError::Io(e) => logger::error_with(what, e),
        BatchError::NoKeySlot => logger::error_with(what, &"No key press slot available"),
    }
}

impl HidController {
    /// Logs a failed batch; a report that timed out or found the host gone marks the input
    /// stale (see `stale`).
    fn failed(&self, what: &str, error: &BatchError) {
        let BatchError::Io(e) = error else { return log_batch_error(what, error) };
        // ENOENT, ENXIO, ENODEV: the device node known from before the gadget was unbound.
        let host_gone = matches!(e.raw_os_error(), Some(libc::ESHUTDOWN | libc::ENOENT | libc::ENXIO | libc::ENODEV));
        if host_gone || e.kind() == std::io::ErrorKind::TimedOut {
            self.mark_stale();
        }
        log_batch_error(what, error);
    }

    fn mark_stale(&self) {
        self.stale.store(true, std::sync::atomic::Ordering::SeqCst);
    }

    /// When the input is stale: releases the keys and buttons the state holds, once the host
    /// takes reports again. Called when USB is configured again; batches do the same first,
    /// under the same lock.
    pub async fn release_if_stale(&self) {
        if self.stale.load(std::sync::atomic::Ordering::SeqCst) {
            let state = self.lock().await;
            self.release_stale(state).await;
        }
    }

    async fn lock(&self) -> StateGuard {
        self.state.clone().lock_owned().await
    }

    /// The release of [`release_if_stale`](Self::release_if_stale), under the state lock.
    /// `None` while the host still takes no reports (it stays stale): the batch fails
    /// without waiting for its own reports to time out too. Any other error is logged and
    /// that part counts as released, so it cannot block all input.
    async fn release_stale(&self, mut state: StateGuard) -> Option<StateGuard> {
        if !self.stale.load(std::sync::atomic::Ordering::SeqCst) {
            return Some(state);
        }
        if state.keyboard != KeyboardReport::default() {
            state = self.write_release(state, HidFunction::Keyboard, vec![0; 8]).await?;
            state.keyboard = KeyboardReport::default();
        }
        if state.absolute.buttons | state.boot_mouse.buttons != 0 {
            // An absolute report always has a position: the release is at the last one sent.
            let (function, report) = if state.absolute.buttons != 0 {
                (HidFunction::AbsoluteMouse, state.absolute.remove_all_buttons().bytes().to_vec())
            } else {
                (HidFunction::BootMouse, vec![0; 4])
            };
            state = self.write_release(state, function, report).await?;
            state.absolute.buttons = 0;
            state.boot_mouse.buttons = 0;
        }
        self.stale.store(false, std::sync::atomic::Ordering::SeqCst);
        Some(state)
    }

    /// One report of [`release_stale`](Self::release_stale); `None` when it timed out.
    async fn write_release(&self, state: StateGuard, function: HidFunction, report: Vec<u8>) -> Option<StateGuard> {
        let (state, result) = match open(&self.device, function, false).await {
            Ok(Some(writer)) => {
                let (state, _, result) = write(state, writer, report, |_| {}).await;
                (state, result)
            }
            Ok(None) => (state, Ok(())),
            Err(e) => (state, Err(e)),
        };
        if let Err(e) = result {
            let timed_out = e.kind() == std::io::ErrorKind::TimedOut;
            log_batch_error("Cannot release the input held before the host stopped taking reports", &BatchError::Io(e));
            if timed_out {
                return None;
            }
        }
        Some(state)
    }

    pub fn new(device: Arc<dyn HidDevice>, usb: Arc<dyn Usb>, screen: Arc<dyn Screen>, allow_replug: bool) -> Self {
        Self {
            device,
            usb,
            state: Arc::default(),
            stale: std::sync::atomic::AtomicBool::new(false),
            allow_replug,
            content: Arc::new(Content { screen, last: std::sync::Mutex::new(None) }),
        }
    }

    /// The part of the screen the host's desktop fills (`content::content_rect`): where the
    /// absolute mouse's range lies. While the frame changes it may be up to
    /// [`CONTENT_MAX_AGE`] old, so that pointer moves do not wait for the frame lock.
    pub async fn content_area(&self) -> Rect {
        let (seq, size) = (self.content.screen.seq(), self.content.screen.size());
        if let Some(c) = self.content.last.lock().unwrap_or_else(|e| e.into_inner()).as_mut()
            && c.size == size
        {
            if c.seq == seq {
                c.at = Instant::now();
            }
            let age = c.at.elapsed();
            if age >= CONTENT_RECHECK && age < CONTENT_MAX_AGE && !c.refreshing {
                c.refreshing = true;
                let content = self.content.clone();
                tokio::task::spawn_blocking(move || content.scan());
            }
            if age < CONTENT_MAX_AGE {
                return c.rect;
            }
        }
        let content = self.content.clone();
        blocking(move || content.scan()).await
    }

    /// Whether the last absolute report was at this screen position: a move there sends nothing.
    pub async fn pointer_at(&self, position: (i16, i16)) -> bool {
        let to = absolute_position(position, self.content_area().await);
        let last = self.state.lock().await.absolute;
        last.id == ABSOLUTE_REPORT_ID && (last.x, last.y) == to
    }

    pub fn absolute_mouse_active(&self) -> bool {
        self.device.absolute_mouse_active()
    }

    /// For a restart in place: the reports the host last got (it keeps holding what they
    /// press) and the batch lock, which stops any further report until the process is
    /// replaced. `None` while a batch runs or its last report is written (try again later).
    /// Call it off the async runtime.
    pub fn freeze(&self) -> Option<(tokio::sync::MutexGuard<'_, HidState>, [u8; HELD_LEN])> {
        let state = self.state.try_lock().ok()?;
        let mut held = [0u8; HELD_LEN];
        held[..8].copy_from_slice(&state.keyboard.0);
        held[8..12].copy_from_slice(&state.boot_mouse.bytes());
        held[12..18].copy_from_slice(&state.absolute.bytes());
        held[18] = self.stale.load(std::sync::atomic::Ordering::SeqCst) as u8;
        Some((state, held))
    }

    /// Takes over what [`Self::freeze`] returned in the previous process, before any batch
    /// (false when one runs already).
    pub fn thaw(&self, held: &[u8; HELD_LEN]) -> bool {
        let Ok(mut state) = self.state.try_lock() else { return false };
        state.keyboard = KeyboardReport(held[..8].try_into().expect("8 bytes"));
        state.boot_mouse = BootMouseReport { buttons: held[8], x: held[9] as i8, y: held[10] as i8, wheel: held[11] as i8 };
        state.absolute =
            AbsoluteMouseReport { id: held[12], buttons: held[13], x: i16::from_le_bytes([held[14], held[15]]), y: i16::from_le_bytes([held[16], held[17]]) };
        self.stale.store(held[18] != 0, std::sync::atomic::Ordering::SeqCst);
        true
    }

    /// Whether a change of mouse type (a re-plug) may happen at all: `--allow-replug`.
    pub fn replug_allowed(&self) -> bool {
        self.allow_replug
    }

    /// Keys and buttons held now, as the reports sent so far left them.
    pub async fn held(&self) -> Held {
        Self::held_in(&*self.state.lock().await)
    }

    /// [`held`](Self::held) without waiting: `None` while a batch is being sent.
    pub fn try_held(&self) -> Option<Held> {
        self.state.try_lock().ok().map(|state| Self::held_in(&state))
    }

    fn held_in(state: &HidState) -> Held {
        let report = state.keyboard.0;
        let mut keys: Vec<u8> = (0..8u8).filter(|i| report[0] & (1 << i) != 0).map(|i| 0xE0 + i).collect();
        keys.extend(report[2..].iter().copied().filter(|k| *k != 0));
        Held { keys, buttons: from_hid_buttons(state.absolute.buttons | state.boot_mouse.buttons) }
    }

    /// Boot keyboard reports: true when sent, or when there is no keyboard node and the
    /// display function is not enabled either (nothing to send to).
    pub async fn send_keyboard(&self, scans: &[KeyScan], reset: bool) -> bool {
        let Some(state) = self.release_stale(self.lock().await).await else { return false };
        let writer = match open(&self.device, HidFunction::Keyboard, false).await {
            Ok(Some(w)) => w,
            Ok(None) => {
                // The gadget is unbound: the host has no keyboard to hold a key on.
                self.mark_stale();
                return !self.usb.display_enabled();
            }
            Err(e) => {
                self.failed("Error in HID keyboard gadget", &BatchError::Io(e));
                return false;
            }
        };

        self.keyboard_batch(state, writer, scans, reset).await
    }

    /// Updates the state after every report written, so a batch that fails midway leaves the
    /// state the host has. A reset always writes its report, in case the host has keys the
    /// state does not know about (a release that failed counts as done).
    async fn keyboard_batch(&self, mut state: StateGuard, mut writer: Box<dyn HidWriter>, scans: &[KeyScan], mut reset: bool) -> bool {
        for scan in scans {
            delay(scan.delay).await;
            let last = state.keyboard;
            let base = if reset { KeyboardReport::default() } else { last };
            let force = std::mem::take(&mut reset);
            let report = match scan.modifier() {
                Some(m) if scan.down => base.add_modifiers(m),
                Some(m) => base.remove_modifiers(m),
                None if scan.down => match base.add_key(scan.usage) {
                    Ok(report) => report,
                    Err(()) => {
                        self.failed("Error in HID keyboard gadget", &BatchError::NoKeySlot);
                        return false;
                    }
                },
                None => base.remove_key(scan.usage),
            };
            if force || report != last {
                let result;
                (state, writer, result) = write(state, writer, report.0.to_vec(), move |state| state.keyboard = report).await;
                if let Err(e) = result {
                    self.failed("Error in HID keyboard gadget", &BatchError::Io(e));
                    return false;
                }
            }
        }
        true
    }

    /// Opens a mouse function for one batch: `Err` is the result to return. Only an explicit
    /// `switch` with `--allow-replug` may change the mouse function; ordinary input and
    /// cleanup never do, whatever they ask for.
    async fn open_mouse(&self, function: HidFunction, switch: bool) -> Result<Box<dyn HidWriter>, PointerResult> {
        match open(&self.device, function, switch && self.allow_replug).await {
            Ok(Some(w)) => Ok(w),
            Ok(None) => {
                self.mark_stale();
                Err(if self.usb.display_enabled() { PointerResult::Failed } else { PointerResult::Sent })
            }
            Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => Err(PointerResult::SwitchRefused),
            Err(e) => {
                self.failed("Error in HID mouse gadget", &BatchError::Io(e));
                Err(PointerResult::Failed)
            }
        }
    }

    /// Boot mouse reports. With `switch`, switches to the boot mouse function if needed and
    /// allowed (see [`open_mouse`](Self::open_mouse)).
    pub async fn send_boot_mouse(&self, events: &[PointerEvent], reset: bool, switch: bool) -> PointerResult {
        let Some(mut state) = self.release_stale(self.lock().await).await else { return PointerResult::Failed };
        let mut writer = match self.open_mouse(HidFunction::BootMouse, switch).await {
            Ok(w) => w,
            Err(result) => return result,
        };

        state.absolute = AbsoluteMouseReport::default();
        let mut reset = reset;
        for event in events {
            delay(event.delay).await;
            let last = state.boot_mouse;
            let base = if reset { BootMouseReport { buttons: 0, ..last } } else { last };
            reset = false;
            let clamp = |v: Option<i16>| v.map_or(0, |v| v.clamp(-127, 127) as i8);
            let report = BootMouseReport {
                buttons: (base.buttons | to_hid_buttons(event.down)) & !to_hid_buttons(event.up),
                x: clamp(event.position.map(|p| p.0)),
                y: clamp(event.position.map(|p| p.1)),
                wheel: event.wheel,
            };
            let result;
            (state, writer, result) = write(state, writer, report.bytes().to_vec(), move |state| state.boot_mouse = report).await;
            if let Err(e) = result {
                self.failed("Error in HID mouse gadget", &BatchError::Io(e));
                return PointerResult::Failed;
            }
        }
        PointerResult::Sent
    }

    /// Absolute mouse reports: positions are screen pixels, scaled to 0..=32767 across the
    /// desktop's area of the screen ([`HidController::content_area`]: the whole screen unless
    /// the host pads a duplicated desktop of another shape with black bars). With `switch`, switches to the absolute mouse function if needed
    /// and allowed.
    pub async fn send_absolute_mouse(&self, events: &[PointerEvent], reset: bool, switch: bool) -> PointerResult {
        let Some(mut state) = self.release_stale(self.lock().await).await else { return PointerResult::Failed };
        let mut writer = match self.open_mouse(HidFunction::AbsoluteMouse, switch).await {
            Ok(w) => w,
            Err(result) => return result,
        };

        state.boot_mouse = BootMouseReport::default();
        let mut reset = reset;
        for event in events {
            delay(event.delay).await;
            let last = state.absolute;
            let base = if reset { last.remove_all_buttons() } else { last };
            let force = std::mem::take(&mut reset);
            let (x, y) = match event.position {
                Some(position) => absolute_position(position, self.content_area().await),
                None => (last.x, last.y),
            };
            let report = AbsoluteMouseReport { id: ABSOLUTE_REPORT_ID, buttons: (base.buttons | to_hid_buttons(event.down)) & !to_hid_buttons(event.up), x, y };

            if force || report != last {
                let result;
                (state, writer, result) = write(state, writer, report.bytes().to_vec(), move |state| state.absolute = report).await;
                if let Err(e) = result {
                    self.failed("Error in HID mouse gadget", &BatchError::Io(e));
                    return PointerResult::Failed;
                }
            }

            if event.wheel != 0 {
                let result;
                (state, writer, result) = write(state, writer, vec![WHEEL_REPORT_ID, event.wheel as u8], |_| {}).await;
                if let Err(e) = result {
                    self.failed("Error in HID mouse gadget", &BatchError::Io(e));
                    return PointerResult::Failed;
                }
            }
        }
        PointerResult::Sent
    }
}

/// The absolute mouse's coordinates of a screen position, in the desktop's `area`.
fn absolute_position((x, y): (i16, i16), area: Rect) -> (i16, i16) {
    (scale_coordinate(offset(x, area.x), area.width), scale_coordinate(offset(y, area.y), area.height))
}

/// A screen position relative to the content area's edge at `start` (negative: in the bar
/// before it, which [`scale_coordinate`] clamps to the edge).
fn offset(position: i16, start: u32) -> i16 {
    (position as i64 - start as i64).clamp(i16::MIN as i64, i16::MAX as i64) as i16
}

/// The middle of pixel `position` of `max` in the mouse's range 0..=32767, clamped to it; 0
/// while the screen size is unknown (`max` 0). Hosts truncate when they map it back to pixels,
/// so a pixel's edge would land on the pixel before it.
pub fn scale_coordinate(position: i16, max: u32) -> i16 {
    if max == 0 {
        return 0;
    }
    let scaled = (2 * position as i64 + 1) * i16::MAX as i64 / (2 * max as i64);
    scaled.clamp(0, i16::MAX as i64) as i16
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fake::{FakeHid, FakeScreen, FakeUsb};

    fn controller() -> (HidController, Arc<FakeHid>) {
        let screen = Arc::new(FakeScreen::new(1000, 500));
        let hid = Arc::new(FakeHid::new());
        let usb = Arc::new(FakeUsb::configured());
        (HidController::new(hid.clone(), usb, screen, true), hid)
    }

    /// Makes the last found content area this old.
    fn age_content(c: &HidController, age: Duration) {
        c.content.last.lock().unwrap().as_mut().unwrap().at = Instant::now() - age;
    }

    #[tokio::test]
    async fn keyboard_reports() {
        let (c, hid) = controller();
        let scans = [
            KeyScan::new(0xE1, true),
            KeyScan::new(0x04, true),
            KeyScan::new(0x04, true),
            KeyScan::new(0x05, true),
            KeyScan::new(0x04, false),
            KeyScan::new(0xE1, false),
            KeyScan::new(0x05, false),
        ];
        assert!(c.send_keyboard(&scans, false).await);
        assert_eq!(
            hid.take(HidFunction::Keyboard),
            vec![
                vec![2, 0, 0, 0, 0, 0, 0, 0],
                vec![2, 0, 4, 0, 0, 0, 0, 0],
                vec![2, 0, 4, 5, 0, 0, 0, 0],
                vec![2, 0, 5, 0, 0, 0, 0, 0],
                vec![0, 0, 5, 0, 0, 0, 0, 0],
                vec![0; 8],
            ]
        );

        // State carries over; reset starts from an empty report.
        assert!(c.send_keyboard(&[KeyScan::new(0x06, true)], false).await);
        assert!(c.send_keyboard(&[KeyScan::new(0x07, true)], true).await);
        assert_eq!(hid.take(HidFunction::Keyboard), vec![vec![0, 0, 6, 0, 0, 0, 0, 0], vec![0, 0, 7, 0, 0, 0, 0, 0]]);
    }

    /// A restart in place: the next process knows what the host holds, so a key-up after it
    /// is sent (not dropped as unchanged), and no report goes out while frozen.
    #[tokio::test]
    async fn held_reports_carry_over_a_restart() {
        let (old, _) = controller();
        assert!(old.send_keyboard(&[KeyScan::new(0xE1, true), KeyScan::new(4, true)], false).await);
        assert!(old.send_absolute_mouse(&[PointerEvent::new(buttons::LEFT, 0, Some((10, 20)), 0, 0)], false, false).await.sent());
        let (guard, held) = old.freeze().unwrap();
        assert!(old.freeze().is_none(), "frozen: no batch runs until the exec");
        drop(guard);

        let (new, hid) = controller();
        assert!(new.thaw(&held));
        assert_eq!(new.held().await, old.held().await);
        assert!(new.send_keyboard(&[KeyScan::new(4, false), KeyScan::new(0xE1, false)], false).await);
        assert_eq!(hid.take(HidFunction::Keyboard), vec![vec![2, 0, 0, 0, 0, 0, 0, 0], vec![0; 8]]);
        assert!(new.send_absolute_mouse(&[PointerEvent::new(0, buttons::LEFT, None, 0, 0)], false, false).await.sent());
        let released = hid.take(HidFunction::AbsoluteMouse);
        assert_eq!(released.len(), 1);
        assert_eq!(released[0][1], 0, "the button is released at the last position");
    }

    #[tokio::test]
    async fn a_timed_out_release_is_sent_when_the_host_is_back() {
        let (c, hid) = controller();
        assert!(c.send_keyboard(&[KeyScan::new(4, true)], false).await);
        hid.take(HidFunction::Keyboard);
        // Suspended host: the key-up times out.
        hid.set_time_out_writes(true);
        assert!(!c.send_keyboard(&[KeyScan::new(4, false)], false).await);
        hid.set_time_out_writes(false);
        // USB configured again: the held key released, once; the mouse (no button held) is
        // left alone, so the pointer does not move.
        c.release_if_stale().await;
        assert_eq!(hid.take(HidFunction::Keyboard), vec![vec![0; 8]]);
        assert!(hid.take(HidFunction::AbsoluteMouse).is_empty());
        c.release_if_stale().await;
        assert!(hid.take(HidFunction::Keyboard).is_empty());
        // A timeout noticed after the host is back: the next batch releases first.
        assert!(c.send_keyboard(&[KeyScan::new(6, true)], false).await);
        hid.set_time_out_writes(true);
        assert!(!c.send_keyboard(&[KeyScan::new(6, false)], false).await);
        hid.set_time_out_writes(false);
        assert!(c.send_keyboard(&[KeyScan::new(7, true), KeyScan::new(7, false)], false).await);
        assert_eq!(hid.take(HidFunction::Keyboard), vec![vec![0, 0, 6, 0, 0, 0, 0, 0], vec![0; 8], vec![0, 0, 7, 0, 0, 0, 0, 0], vec![0; 8]]);
        // A button left held: while the host is still away a batch fails at the release
        // (one timeout, not two); once back, the release comes first, at the last position.
        assert!(c.send_absolute_mouse(&[PointerEvent::new(buttons::LEFT, 0, Some((10, 20)), 0, 0)], false, false).await.sent());
        hid.take(HidFunction::AbsoluteMouse);
        hid.set_time_out_writes(true);
        assert!(!c.send_absolute_mouse(&[PointerEvent::new(0, buttons::LEFT, None, 0, 0)], false, false).await.sent());
        assert!(!c.send_keyboard(&[KeyScan::new(8, true), KeyScan::new(8, false)], false).await);
        hid.set_time_out_writes(false);
        assert_eq!(c.held().await.buttons, buttons::LEFT);
        assert!(c.send_keyboard(&[KeyScan::new(8, true), KeyScan::new(8, false)], false).await);
        let released = hid.take(HidFunction::AbsoluteMouse);
        assert_eq!(released.len(), 1);
        assert_eq!(released[0][1], 0);
        assert_eq!(hid.take(HidFunction::Keyboard).len(), 2);
        assert!(c.held().await.is_empty());
        // A release that fails otherwise (EIO) is dropped: it does not block the input.
        assert!(c.send_keyboard(&[KeyScan::new(9, true)], false).await);
        hid.set_time_out_writes(true);
        assert!(!c.send_keyboard(&[KeyScan::new(9, false)], false).await);
        hid.set_time_out_writes(false);
        hid.set_fail_writes(true);
        c.release_if_stale().await;
        hid.set_fail_writes(false);
        hid.take(HidFunction::Keyboard);
        assert!(c.held().await.is_empty());
        assert!(c.send_keyboard(&[KeyScan::new(10, true), KeyScan::new(10, false)], false).await);
        assert_eq!(hid.take(HidFunction::Keyboard).len(), 2);
        // An ordinary failure (EIO) does not mark it.
        hid.set_fail_writes(true);
        assert!(!c.send_keyboard(&[KeyScan::new(5, true)], false).await);
        hid.set_fail_writes(false);
        c.release_if_stale().await;
        assert!(hid.take(HidFunction::Keyboard).is_empty());
    }

    #[tokio::test]
    async fn a_host_that_reset_holds_nothing() {
        const F2: u8 = 0x3B;
        let (c, hid) = controller();
        // The host restarts with F2 and a button down: the bus reset disables the functions
        // before their releases.
        assert!(c.send_keyboard(&[KeyScan::new(F2, true)], false).await);
        assert!(c.send_absolute_mouse(&[PointerEvent::new(buttons::LEFT, 0, Some((10, 20)), 0, 0)], false, false).await.sent());
        hid.set_shut_down(true);
        assert!(!c.send_keyboard(&[KeyScan::new(F2, false)], false).await);
        hid.set_shut_down(false);
        hid.take(HidFunction::Keyboard);
        c.release_if_stale().await;
        assert!(c.held().await.is_empty());
        hid.take(HidFunction::Keyboard);
        // The next press is sent, and nothing else goes with it.
        assert!(c.send_keyboard(&[KeyScan::new(F2, true), KeyScan::new(F2, false), KeyScan::new(4, true)], false).await);
        assert_eq!(hid.take(HidFunction::Keyboard), vec![vec![0, 0, F2, 0, 0, 0, 0, 0], vec![0; 8], vec![0, 0, 4, 0, 0, 0, 0, 0]]);

        // The same when the gadget is unbound meanwhile: the known device node is gone, and
        // then there is none.
        for (held, next) in [(4, 5), (5, 6)] {
            hid.set_present(false);
            assert!(!c.send_keyboard(&[KeyScan::new(held, false)], false).await);
            if held == 5 {
                assert!(!c.send_keyboard(&[KeyScan::new(held, false)], false).await);
            }
            hid.set_present(true);
            assert!(c.send_keyboard(&[KeyScan::new(next, true)], false).await);
            assert_eq!(c.held().await.keys, vec![next]);
        }
    }

    /// Starts a batch and drops it while its first report waits for the host, as when its
    /// client leaves. The host takes the report once the sender returned is dropped.
    async fn drop_mid_write<T: Send + 'static>(hid: &FakeHid, batch: impl Future<Output = T> + Send + 'static) -> tokio::sync::oneshot::Sender<()> {
        let (waits, go) = hid.hold_next_write();
        let batch = tokio::spawn(batch);
        waits.await.unwrap();
        batch.abort();
        assert!(batch.await.is_err_and(|e| e.is_cancelled()));
        go
    }

    #[tokio::test]
    async fn a_release_follows_the_last_report_of_a_dropped_batch() {
        let (c, hid) = controller();
        let c = Arc::new(c);
        let keyboard = |scan: KeyScan, reset: bool| {
            let c = c.clone();
            async move { c.send_keyboard(&[scan], reset).await }
        };
        let mouse = |event: PointerEvent, reset: bool| {
            let c = c.clone();
            async move { c.send_absolute_mouse(&[event], reset, false).await.sent() }
        };
        let release_keys = || keyboard(KeyScan::new(0xE1, false), true);

        let go = drop_mid_write(&hid, keyboard(KeyScan::new(4, true), false)).await;
        assert!(c.freeze().is_none(), "a report is on its way");
        let release = tokio::spawn(release_keys());
        tokio::time::sleep(Duration::from_millis(50)).await;
        drop(go);
        assert!(release.await.unwrap());
        assert_eq!(hid.take(HidFunction::Keyboard), vec![vec![0, 0, 4, 0, 0, 0, 0, 0], vec![0; 8]]);

        // The button goes up where that report took the pointer.
        let go = drop_mid_write(&hid, mouse(PointerEvent::new(buttons::LEFT, 0, Some((500, 250)), 0, 0), false)).await;
        let release = tokio::spawn(mouse(PointerEvent::new(0, buttons::ALL, None, 0, 0), true));
        tokio::time::sleep(Duration::from_millis(50)).await;
        drop(go);
        assert!(release.await.unwrap());
        assert_eq!(hid.take(HidFunction::AbsoluteMouse), vec![vec![1, 1, 0x0F, 0x40, 0x20, 0x40], vec![1, 0, 0x0F, 0x40, 0x20, 0x40]]);

        // A key-up that never gets through, nor does the release after it: the key is still
        // released when the host is back.
        assert!(keyboard(KeyScan::new(4, true), false).await);
        hid.set_time_out_writes(true);
        drop(drop_mid_write(&hid, keyboard(KeyScan::new(4, false), false)).await);
        assert!(!release_keys().await);
        hid.set_time_out_writes(false);
        hid.take(HidFunction::Keyboard);
        c.release_if_stale().await;
        assert_eq!(hid.take(HidFunction::Keyboard), vec![vec![0; 8]]);
        assert!(c.held().await.is_empty());
    }

    #[tokio::test]
    async fn seventh_key_fails() {
        let (c, hid) = controller();
        let scans: Vec<KeyScan> = (4..11).map(|k| KeyScan::new(k, true)).collect();
        assert!(!c.send_keyboard(&scans, false).await);
        assert_eq!(hid.take(HidFunction::Keyboard).last(), Some(&vec![0, 0, 4, 5, 6, 7, 8, 9]));

        // The six keys written are held, so releasing them sends release reports.
        let releases: Vec<KeyScan> = (4..10).map(|k| KeyScan::new(k, false)).collect();
        assert!(c.send_keyboard(&releases, false).await);
        let sent = hid.take(HidFunction::Keyboard);
        assert_eq!(sent.len(), 6);
        assert_eq!(sent.last(), Some(&vec![0; 8]));
    }

    #[tokio::test]
    async fn reset_always_writes() {
        // The state says nothing is held, but the host may have a key whose release failed.
        let (c, hid) = controller();
        assert!(c.send_keyboard(&[KeyScan::new(0xE1, false)], true).await);
        assert_eq!(hid.take(HidFunction::Keyboard), vec![vec![0; 8]]);
        let release = [PointerEvent::new(buttons::NONE, buttons::ALL, None, 0, 0)];
        assert!(c.send_absolute_mouse(&release, true, false).await.sent());
        assert_eq!(hid.take(HidFunction::AbsoluteMouse), vec![vec![1, 0, 0, 0, 0, 0]]);
    }

    #[tokio::test]
    async fn absolute_mouse_scaling_and_wheel() {
        let (c, hid) = controller();
        let events = [
            PointerEvent::new(buttons::NONE, buttons::NONE, Some((500, 250)), 0, 0),
            PointerEvent::new(buttons::LEFT, buttons::NONE, None, 0, 0),
            PointerEvent::new(buttons::NONE, buttons::NONE, None, -1, 0),
            PointerEvent::new(buttons::NONE, buttons::LEFT, Some((2000, -5)), 0, 0),
        ];
        assert!(c.send_absolute_mouse(&events, false, false).await.sent());
        assert_eq!(
            hid.take(HidFunction::AbsoluteMouse),
            vec![vec![1, 0, 0x0F, 0x40, 0x20, 0x40], vec![1, 1, 0x0F, 0x40, 0x20, 0x40], vec![2, 0xFF], vec![1, 0, 0xFF, 0x7F, 0, 0],]
        );
    }

    #[tokio::test]
    async fn absolute_mouse_covers_the_desktop_between_black_bars() {
        // A 4:3 desktop duplicated onto 1600x900: black bars of 200 pixels on both sides.
        let screen = Arc::new(FakeScreen::new(1600, 900));
        screen.fill(Rect { x: 200, y: 0, width: 1200, height: 900 }, 0x8410);
        let hid = Arc::new(FakeHid::new());
        let c = HidController::new(hid.clone(), Arc::new(FakeUsb::configured()), screen.clone(), true);
        assert_eq!(c.content_area().await, Rect { x: 200, y: 0, width: 1200, height: 900 });
        let moves = [(200, 0), (800, 450), (1400, 900), (50, 450), (1550, 450)];
        let events: Vec<PointerEvent> = moves.iter().map(|&p| PointerEvent::new(buttons::NONE, buttons::NONE, Some(p), 0, 0)).collect();
        assert!(c.send_absolute_mouse(&events, true, false).await.sent());
        let xs: Vec<i16> = hid.take(HidFunction::AbsoluteMouse).iter().map(|r| i16::from_le_bytes([r[2], r[3]])).collect();
        // The left edge of the desktop, its centre, its right edge, then a point in each bar
        // (clamped to the nearest edge).
        assert_eq!(xs, vec![13, 16397, 32767, 0, 32767]);

        // Without bars the whole screen counts again, once the frame changed and the found
        // area is too old.
        screen.fill(Rect { x: 0, y: 0, width: 1600, height: 900 }, 0x8410);
        age_content(&c, CONTENT_MAX_AGE);
        assert_eq!(c.content_area().await, Rect { x: 0, y: 0, width: 1600, height: 900 });
    }

    #[tokio::test]
    async fn boot_mouse_writes_every_event() {
        let (c, hid) = controller();
        let events = [
            PointerEvent::new(buttons::RIGHT, buttons::NONE, Some((300, -300)), 1, 0),
            PointerEvent::new(buttons::NONE, buttons::NONE, None, 0, 0),
            PointerEvent::new(buttons::NONE, buttons::NONE, None, 0, 0),
        ];
        assert!(c.send_boot_mouse(&events, false, true).await.sent());
        assert_eq!(hid.take(HidFunction::BootMouse), vec![vec![2, 127, 0x81, 1], vec![2, 0, 0, 0], vec![2, 0, 0, 0]]);
        assert!(c.send_boot_mouse(&[PointerEvent::default()], true, false).await.sent());
        assert_eq!(hid.take(HidFunction::BootMouse), vec![vec![0, 0, 0, 0]]);
    }

    #[tokio::test]
    async fn missing_node_depends_on_display() {
        let screen = Arc::new(FakeScreen::new(100, 100));
        let hid = Arc::new(FakeHid::new());
        hid.set_present(false);
        let usb = Arc::new(FakeUsb::configured());
        let c = HidController::new(hid.clone(), usb.clone(), screen, false);
        assert!(!c.send_keyboard(&[KeyScan::new(4, true)], false).await);
        usb.set_display_enabled(false);
        assert!(c.send_keyboard(&[KeyScan::new(4, true)], false).await);
    }

    #[tokio::test]
    async fn only_an_explicit_allowed_change_switches_the_mouse() {
        let screen = Arc::new(FakeScreen::new(100, 100));
        let hid = Arc::new(FakeHid::new());
        let usb = Arc::new(FakeUsb::configured());
        let event = [PointerEvent::new(buttons::LEFT, buttons::NONE, Some((1, 1)), 0, 0)];
        // Without --allow-replug, even an explicit change (and with the display off) is refused.
        let c = HidController::new(hid.clone(), usb.clone(), screen.clone(), false);
        usb.set_display_enabled(false);
        assert_eq!(c.send_boot_mouse(&event, true, true).await, PointerResult::SwitchRefused);
        assert!(hid.take(HidFunction::BootMouse).is_empty());
        assert_eq!(hid.switches(), 0);

        // With it, ordinary input still never switches; the explicit change does.
        let c = HidController::new(hid.clone(), usb.clone(), screen, true);
        assert_eq!(c.send_boot_mouse(&event, false, false).await, PointerResult::SwitchRefused);
        assert_eq!(hid.switches(), 0);
        assert!(c.send_absolute_mouse(&event, false, false).await.sent());
        assert_eq!(c.held().await, Held { keys: vec![], buttons: buttons::LEFT });
        assert!(c.send_boot_mouse(&[PointerEvent::default()], true, true).await.sent());
        assert_eq!(hid.switches(), 1);
        assert!(!c.absolute_mouse_active());
    }

    #[tokio::test]
    async fn held_keys() {
        let (c, _) = controller();
        assert!(c.send_keyboard(&[KeyScan::new(0xE0, true), KeyScan::new(0x04, true)], false).await);
        assert_eq!(c.held().await, Held { keys: vec![0xE0, 0x04], buttons: 0 });
        assert!(c.send_keyboard(&[KeyScan::new(0xE1, false)], true).await);
        assert!(c.held().await.is_empty());
    }

    #[test]
    fn coordinate_scaling() {
        assert_eq!(scale_coordinate(0, 1920), 8);
        assert_eq!(scale_coordinate(1919, 1920), 32758);
        assert_eq!(scale_coordinate(1920, 1920), 32767);
        assert_eq!(scale_coordinate(i16::MAX, 1), 32767);
        assert_eq!(scale_coordinate(-1, 1920), 0);
        assert_eq!(scale_coordinate(100, 0), 0);
    }

    #[test]
    fn every_pixel_gets_its_own_position() {
        for size in [600u32, 768, 900, 1024, 1080, 1280, 1600, 1920] {
            for pixel in 0..size {
                let sent = scale_coordinate(pixel as i16, size) as u64;
                // The two ways hosts map it back: over 32768 steps, or through the 65536 of
                // Windows' normalized coordinates.
                assert_eq!(sent * size as u64 / 32768, pixel as u64, "{size}");
                assert_eq!(sent * 65535 / 32767 * size as u64 / 65536, pixel as u64, "{size}");
            }
        }
    }

    /// The publisher holds the frame lock while it waits for a frame sync: a pointer move
    /// must neither wait for it nor block the async thread it runs on.
    #[tokio::test]
    async fn a_move_does_not_wait_for_the_frame_lock() {
        use std::sync::mpsc;
        let pipeline = crate::pipeline::Pipeline::new(&crate::parse_options(&["-l", "127.0.0.1:0"]).unwrap());
        let c = HidController::new(Arc::new(FakeHid::new()), Arc::new(FakeUsb::configured()), pipeline.clone(), true);
        // A 1920x1080 frame, gray between black bars of `bar` pixels.
        let draw = |bar: usize| {
            let mut frame = pipeline.store.lock();
            for row in frame.pixels_mut().as_chunks_mut::<1920>().0 {
                row.fill(0);
                row[bar..1920 - bar].fill(0x8410);
            }
            let mut tiles = video::DirtyTiles::with_size(1920, 1080);
            tiles.set_all();
            frame.update(&tiles, None);
        };
        draw(0);
        assert_eq!(c.content_area().await, Rect { x: 0, y: 0, width: 1920, height: 1080 });

        // The frame changed, so a move looks for its bars again, while the lock is held.
        draw(240);
        let (locked_tx, locked) = mpsc::channel();
        let (release, released) = mpsc::channel::<()>();
        let store = pipeline.store.clone();
        let publisher = std::thread::spawn(move || {
            let _frame = store.lock();
            locked_tx.send(()).unwrap();
            released.recv_timeout(Duration::from_secs(10)).is_ok()
        });
        locked.recv().unwrap();
        for x in 800..810 {
            // Again for each, so that the area never gets too old on a busy machine.
            age_content(&c, CONTENT_RECHECK);
            assert!(c.send_absolute_mouse(&[PointerEvent::new(0, 0, Some((x, 450)), 0, 0)], false, false).await.sent());
        }
        // Each look at the frame holds the area until it ends.
        assert_eq!(Arc::strong_count(&c.content), 2, "one look at the new frame for all the moves");
        let _ = release.send(());
        assert!(publisher.join().unwrap(), "a move waited for the frame lock");

        // The bars it found meanwhile are used from then on.
        let deadline = Instant::now() + Duration::from_secs(10);
        while Arc::strong_count(&c.content) > 1 {
            assert!(Instant::now() < deadline, "the look at the new frame never ends");
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
        assert_eq!(c.content.last.lock().unwrap().as_ref().unwrap().rect.x, 240);
    }
}
