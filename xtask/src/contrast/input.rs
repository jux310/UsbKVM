//! Input checks: real key, mouse and touch events in the viewer, and the requests they send.

use std::time::{Duration, Instant};

use serde_json::{Value, json};

use super::chrome::{Browser, Page};
use super::mock::State;

const DEADLINE: Duration = Duration::from_secs(10);

/// CDP `modifiers` bits.
const CTRL: u32 = 2;
const META: u32 = 4;

const LOCK_WITH_PASSWORD: &str = "idle lock with a password while a key hangs";

/// Makes the page's keyboard and mouse requests wait for `goOn()`, except those that outlive it.
const HOLD_REQUESTS: &str = "(() => {
  const held = new Promise(done => window.goOn = done);
  if (window.holdRequests) return holdRequests(held);
  const real = window.fetch;
  let gate = held;
  window.holdRequests = next => { gate = next; };
  window.sentInput = [];
  window.answeredInput = 0;
  window.fetch = async (url, init) => {
    if ((url === '/kvm/keyboard' || url === '/kvm/pointer') && !init.keepalive) {
      const {keys = [], events = []} = JSON.parse(init.body);
      sentInput.push(...keys.map(k => `${k.scanCode} ${k.isDown}`), ...events.map(e => `left ${e.left}`));
      await gate;
      const response = await real(url, init);
      answeredInput++;
      return response;
    }
    return real(url, init);
  };
})()";

/// Locks the page after 2 s without input (the select offers minutes).
const LOCK_SOON: &str = "const s = document.getElementById('idle-lock-select'); s.add(new Option('2 seconds', '2')); \
                         s.value = '2'; s.dispatchEvent(new Event('change'))";

struct Viewer<'a> {
    page: &'a Page<'a>,
    state: &'a State,
}

type Check = fn(&Viewer) -> Result<(), String>;

struct Case {
    name: &'static str,
    phone: bool,
    /// `navigator.platform`
    platform: &'static str,
    check: Check,
}

/// How the names of the checks end that run with Caps Lock on at the remote computer.
const CAPS_LOCK_ON: &str = "with Caps Lock on";

const CASES: &[Case] = &[
    Case { name: "typing order", phone: false, platform: "Win32", check: typing_order },
    Case { name: "Cmd and Caps Lock on a Mac", phone: false, platform: "MacIntel", check: mac_keys },
    Case { name: "leaving with Alt held", phone: false, platform: "Win32", check: leaving_with_alt },
    Case { name: "failed releases", phone: false, platform: "Win32", check: failed_releases },
    Case { name: "reload with Ctrl held", phone: false, platform: "Win32", check: reload_with_ctrl },
    Case { name: "drag past the image", phone: false, platform: "Win32", check: drag_past_the_image },
    Case { name: "wheel", phone: false, platform: "Win32", check: wheel },
    Case { name: "layout that failed to load", phone: false, platform: "Win32", check: layout_retry },
    Case { name: "text with Caps Lock on", phone: false, platform: "Win32", check: text_with_caps_lock },
    Case { name: "clicks around Ctrl", phone: false, platform: "Win32", check: clicks_around_ctrl },
    Case { name: "clicks before a paste or another window", phone: false, platform: "MacIntel", check: clicks_before_modifiers_go },
    Case { name: "idle lock during a long text", phone: false, platform: "Win32", check: idle_lock_during_text },
    Case { name: "reload with a second press on its way", phone: false, platform: "Win32", check: reload_with_second_press },
    Case { name: "idle lock while a mouse move hangs", phone: false, platform: "Win32", check: idle_lock_with_hung_move },
    Case { name: LOCK_WITH_PASSWORD, phone: false, platform: "Win32", check: idle_lock_with_hung_key },
    Case { name: "full screen", phone: false, platform: "Win32", check: full_screen },
    Case { name: "phone keyboard", phone: true, platform: "Linux armv8l", check: phone_keyboard },
    Case { name: "phone shortcut with Caps Lock on", phone: true, platform: "Linux armv8l", check: phone_shortcut },
    Case { name: "phone correction after the cursor moved", phone: true, platform: "Linux armv8l", check: phone_correction },
    Case { name: "three-finger tap", phone: true, platform: "Linux armv8l", check: three_finger_tap },
    Case { name: "touch gestures", phone: true, platform: "Linux armv8l", check: touch_gestures },
];

/// Runs every check on a page of its own; returns how many there are.
pub fn run(browser: &Browser, origin: &str, state: &State) -> Result<usize, String> {
    let mut failures = Vec::new();
    for case in CASES {
        state.set(true, false, false, false, false, false);
        state.set_caps_lock(case.name.ends_with(CAPS_LOCK_ON));
        let page = browser.new_page(if case.phone { (390, 844) } else { (1280, 832) }, case.phone, "light")?;
        let viewer = Viewer { page: &page, state };
        if let Err(e) = viewer.open(origin, case).and_then(|()| (case.check)(&viewer)) {
            failures.push(format!("input, {}: {e}", case.name));
        }
        page.close();
    }
    if failures.is_empty() { Ok(CASES.len()) } else { Err(failures.join("\n")) }
}

impl Viewer<'_> {
    fn open(&self, origin: &str, case: &Case) -> Result<(), String> {
        self.page.call("Emulation.setUserAgentOverride", json!({"userAgent": "Mozilla/5.0", "platform": case.platform}))?;
        self.page.call("Emulation.setFocusEmulationEnabled", json!({"enabled": true}))?;
        if case.name == "layout that failed to load" {
            self.state.fail_next("/kvm/kbd/kbdusx.json", 1);
        }
        if case.name == LOCK_WITH_PASSWORD {
            self.state.set(true, false, false, true, false, false);
        }
        self.page.navigate(&format!("{origin}/kvm/viewer.html"))?;
        self.wait_live()?;
        self.page.evaluate("document.getElementById('screen-canvas').focus()")?;
        self.state.clear_input();
        Ok(())
    }

    fn wait_live(&self) -> Result<(), String> {
        self.page.wait_for("document.body.hasAttribute('data-usb-attached') && document.body.dataset.videoState === 'live'", Duration::from_secs(20))
    }

    /// Waits until the requests since the last call sent exactly these events.
    fn expect(&self, path: &str, list: &str, expected: &[Value]) -> Result<(), String> {
        let deadline = Instant::now() + DEADLINE;
        loop {
            let got = self.state.input(path, list);
            if got == expected {
                self.state.clear_input();
                return Ok(());
            }
            if Instant::now() > deadline || got.len() > expected.len() {
                return Err(format!("{path} got {}, not {}", json!(got), json!(expected)));
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    /// `(usage, pressed)` for each key event.
    fn expect_keys(&self, expected: &[(u8, bool)]) -> Result<(), String> {
        let deadline = Instant::now() + DEADLINE;
        loop {
            let keys = self.state.input("/kvm/keyboard", "keys");
            let got: Vec<(u64, bool)> = keys.iter().map(|k| (k["scanCode"].as_u64().unwrap_or(0), k["isDown"] == true)).collect();
            if got.iter().copied().eq(expected.iter().map(|&(usage, is_down)| (u64::from(usage), is_down))) {
                self.state.clear_input();
                return Ok(());
            }
            if Instant::now() > deadline || got.len() > expected.len() {
                return Err(format!("the keys were {got:?}, not {expected:?}"));
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    fn expect_mouse(&self, expected: &[Value]) -> Result<(), String> {
        self.expect("/kvm/pointer", "events", expected)
    }

    fn key(&self, kind: &str, code: &str, key: &str, modifiers: u32) -> Result<(), String> {
        self.page.call("Input.dispatchKeyEvent", json!({"type": kind, "code": code, "key": key, "modifiers": modifiers})).map(|_| ())
    }

    fn mouse(&self, kind: &str, x: f64, y: f64, held: bool) -> Result<(), String> {
        let button = if kind == "mouseMoved" { "none" } else { "left" };
        let params = json!({"type": kind, "x": x, "y": y, "button": button, "buttons": u8::from(held), "clickCount": 1});
        self.page.call("Input.dispatchMouseEvent", params).map(|_| ())
    }

    fn touch(&self, kind: &str, points: &[(f64, f64)]) -> Result<(), String> {
        let points: Vec<Value> = points.iter().enumerate().map(|(id, (x, y))| json!({"x": x, "y": y, "id": id})).collect();
        self.page.call("Input.dispatchTouchEvent", json!({"type": kind, "touchPoints": points})).map(|_| ())
    }

    /// Lets the page's own timers up to `ms` run.
    fn wait_page(&self, ms: u32) -> Result<(), String> {
        self.page.evaluate(&format!("new Promise(done => setTimeout(done, {ms}))")).map(|_| ())
    }

    /// Left, top, width and height of an element.
    fn rect(&self, id: &str) -> Result<[f64; 4], String> {
        let rect = self
            .page
            .evaluate(&format!("(() => {{ const r = document.getElementById('{id}').getBoundingClientRect(); return [r.x, r.y, r.width, r.height]; }})()"))?;
        serde_json::from_value(rect).map_err(|e| e.to_string())
    }

    fn center(&self, id: &str) -> Result<(f64, f64), String> {
        let [x, y, w, h] = self.rect(id)?;
        Ok((x + w / 2.0, y + h / 2.0))
    }

    fn tap(&self, id: &str) -> Result<(), String> {
        let (x, y) = self.center(id)?;
        self.touch("touchStart", &[(x, y)])?;
        self.touch("touchEnd", &[])
    }

    /// Taps a key of the keys panel, once it is done with the last tap.
    fn tap_key(&self, vkey: &str) -> Result<(), String> {
        let key = format!("document.querySelector('[data-vkey=\"{vkey}\"]')");
        self.page.wait_for(&format!("!{key}.classList.contains('async-running')"), DEADLINE)?;
        self.page.evaluate(&format!("{key}.id = 'tappedKey'"))?;
        self.tap("tappedKey")?;
        self.page.evaluate("document.getElementById('tappedKey').removeAttribute('id')").map(|_| ())
    }

    fn open_phone_keyboard(&self) -> Result<(), String> {
        self.tap("softKeyboardButton")?;
        self.page.wait_for("document.activeElement.id === 'phoneKeyboard'", DEADLINE)
    }

    fn compose(&self, text: &str) -> Result<(), String> {
        self.page.call("Input.imeSetComposition", json!({"text": text, "selectionStart": text.len(), "selectionEnd": text.len()})).map(|_| ())
    }

    fn insert_text(&self, text: &str) -> Result<(), String> {
        self.page.call("Input.insertText", json!({"text": text})).map(|_| ())
    }

    /// From now on no keyboard or mouse request leaves the page until [`go_on`](Self::go_on).
    /// `sentInput` is what the page asked to send, in order.
    fn hold_requests(&self) -> Result<(), String> {
        self.page.evaluate(HOLD_REQUESTS).map(|_| ())
    }

    fn go_on(&self) -> Result<(), String> {
        self.page.evaluate("goOn()").map(|_| ())
    }

    /// Presses a key and waits until the page knows that it arrived (the mock knows before).
    fn hold_key(&self, code: &str, key: &str, usage: u8, modifiers: u32) -> Result<(), String> {
        self.hold_requests()?;
        self.key("rawKeyDown", code, key, modifiers)?;
        self.go_on()?;
        self.page.wait_for("answeredInput === 1", DEADLINE)?;
        self.expect_keys(&[(usage, true)])
    }

    fn leave_window(&self) -> Result<(), String> {
        self.page.evaluate("window.dispatchEvent(new Event('blur'))").map(|_| ())
    }
}

fn typing_order(v: &Viewer) -> Result<(), String> {
    // Shift+A, then keys that overlap, as fast typing does.
    v.key("rawKeyDown", "ShiftLeft", "Shift", 8)?;
    v.key("rawKeyDown", "KeyA", "A", 8)?;
    v.key("keyUp", "KeyA", "A", 8)?;
    v.key("keyUp", "ShiftLeft", "Shift", 0)?;
    v.key("rawKeyDown", "KeyB", "b", 0)?;
    v.key("rawKeyDown", "KeyC", "c", 0)?;
    v.key("keyUp", "KeyB", "b", 0)?;
    v.key("keyUp", "KeyC", "c", 0)?;
    v.expect_keys(&[(225, true), (4, true), (4, false), (225, false), (5, true), (6, true), (5, false), (6, false)])
}

fn mac_keys(v: &Viewer) -> Result<(), String> {
    // Cmd+R: macOS sends no keyup for the R.
    v.key("rawKeyDown", "MetaLeft", "Meta", META)?;
    v.key("rawKeyDown", "KeyR", "r", META)?;
    v.expect_keys(&[(227, true), (21, true), (21, false)])?;
    v.key("keyUp", "MetaLeft", "Meta", 0)?;
    v.expect_keys(&[(227, false)])?;
    // Caps Lock on, then off: two presses.
    v.key("rawKeyDown", "CapsLock", "CapsLock", 0)?;
    v.expect_keys(&[(57, true), (57, false)])?;
    v.key("keyUp", "CapsLock", "CapsLock", 0)?;
    v.expect_keys(&[(57, true), (57, false)])
}

fn leaving_with_alt(v: &Viewer) -> Result<(), String> {
    v.key("rawKeyDown", "AltLeft", "Alt", 1)?;
    v.expect_keys(&[(226, true)])?;
    v.leave_window()?;
    // A Ctrl tap, so that Alt alone does not open the menu bar.
    v.expect_keys(&[(224, true), (224, false), (226, false)])
}

fn failed_releases(v: &Viewer) -> Result<(), String> {
    v.key("rawKeyDown", "KeyA", "a", 0)?;
    v.expect_keys(&[(4, true)])?;
    v.state.fail_next("/kvm/keyboard", 2);
    v.key("keyUp", "KeyA", "a", 0)?;
    v.expect_keys(&[(4, false)])?;

    let (x, y) = v.center("screen-canvas")?;
    v.mouse("mousePressed", x, y, true)?;
    v.expect_mouse(&[json!({"left": true, "x": 960, "y": 540})])?;
    v.state.fail_next("/kvm/pointer", 2);
    v.mouse("mouseReleased", x, y, false)?;
    v.expect_mouse(&[json!({"left": false})])
}

fn reload_with_ctrl(v: &Viewer) -> Result<(), String> {
    v.hold_key("ControlLeft", "Control", 224, CTRL)?;
    v.page.call("Page.reload", json!({}))?;
    v.expect_keys(&[(224, false)])
}

fn drag_past_the_image(v: &Viewer) -> Result<(), String> {
    let [left, top, width, height] = v.rect("screen-canvas")?;
    let pixel = |x: f64, y: f64| {
        let along = |offset: f64, shown: f64, pixels: f64| ((offset + 0.5) / shown * pixels).floor().clamp(0.0, pixels - 1.0) as i64;
        (along(x - left, width, 1920.0), along(y - top, height, 1080.0))
    };
    let (x, y) = (left + (width * 0.6).floor(), top + (height * 0.5).floor());
    let start = pixel(x, y);
    // Over the toolbar, whose own coordinates start elsewhere.
    let (bar_x, bar_y) = (left + (width * 0.9).floor(), 15.0);
    let end = pixel(bar_x, bar_y);
    if bar_y >= top || end.1 != 0 {
        return Err("the toolbar is not above the image".into());
    }
    v.mouse("mousePressed", x, y, true)?;
    v.mouse("mouseMoved", bar_x, bar_y, true)?;
    v.mouse("mouseReleased", bar_x, bar_y, false)?;
    v.expect_mouse(&[json!({"left": true, "x": start.0, "y": start.1}), json!({"x": end.0, "y": end.1}), json!({"left": false, "x": end.0, "y": end.1})])?;
    // Nothing held: the toolbar is not the screen. The last row and column of the image are reached.
    v.mouse("mouseMoved", bar_x, bar_y, false)?;
    v.mouse("mouseMoved", left + width - 1.0, top + height - 1.0, false)?;
    v.expect_mouse(&[json!({"x": 1919, "y": 1079})])
}

fn wheel(v: &Viewer) -> Result<(), String> {
    let (x, y) = v.center("screen-canvas")?;
    let turn = |dx: f64, dy: f64| v.page.call("Input.dispatchMouseEvent", json!({"type": "mouseWheel", "x": x, "y": y, "deltaX": dx, "deltaY": dy}));
    let notch = |n: i8| json!({"wheel": n, "x": 960, "y": 540});
    // A horizontal swipe sends nothing.
    turn(40.0, 0.0)?;
    turn(0.0, 100.0)?;
    v.expect_mouse(&[notch(-1)])?;
    turn(0.0, -300.0)?;
    v.expect_mouse(&[notch(3)])
}

fn send_text(v: &Viewer, text: &str) -> Result<(), String> {
    let text = json!(text);
    v.page
        .evaluate(&format!(
            "const text = document.getElementById('type-text'); text.value = {text}; text.dispatchEvent(new Event('input')); document.getElementById('type-text-send').click()"
        ))
        .map(|_| ())
}

fn layout_retry(v: &Viewer) -> Result<(), String> {
    send_text(v, "hi")?;
    v.expect_keys(&[(11, true), (11, false), (12, true), (12, false)])
}

fn text_with_caps_lock(v: &Viewer) -> Result<(), String> {
    v.page.wait_for("document.getElementById('caps-lock').classList.contains('locked')", DEADLINE)?;
    send_text(v, "hI1")?;
    v.expect_keys(&[(225, true), (11, true), (11, false), (225, false), (12, true), (12, false), (30, true), (30, false)])?;
    // With Ctrl held it is a shortcut, not text.
    v.key("rawKeyDown", "ControlLeft", "Control", CTRL)?;
    v.expect_keys(&[(224, true)])?;
    v.page.wait_for("!document.getElementById('type-text-send').classList.contains('async-running')", DEADLINE)?;
    v.page.evaluate("document.getElementById('type-text').value = 'c'; document.getElementById('type-text-send').click()")?;
    v.expect_keys(&[(6, true), (6, false)])
}

fn clicks_around_ctrl(v: &Viewer) -> Result<(), String> {
    let (x, y) = v.center("screen-canvas")?;
    let click = || {
        v.mouse("mousePressed", x, y, true)?;
        v.mouse("mouseReleased", x, y, false)
    };
    v.hold_requests()?;
    // A slow request with the A: what follows it waits.
    v.key("rawKeyDown", "KeyA", "a", 0)?;
    v.key("rawKeyDown", "ControlLeft", "Control", CTRL)?;
    click()?;
    v.key("keyUp", "ControlLeft", "Control", 0)?;
    click()?;
    v.go_on()?;
    expect_sent(v, &["4 true", "224 true", "left true", "left false", "224 false", "left true", "left false"])
}

/// Whether the page asked to send exactly these events, in this order.
fn expect_sent(v: &Viewer, expected: &[&str]) -> Result<(), String> {
    let all_sent = v.page.wait_for(&format!("sentInput.length >= {}", expected.len()), DEADLINE);
    let sent = v.page.evaluate("sentInput")?;
    if sent != json!(expected) {
        return Err(format!("the page sent {sent}, not {}", json!(expected)));
    }
    all_sent
}

fn clicks_before_modifiers_go(v: &Viewer) -> Result<(), String> {
    let (x, y) = v.center("screen-canvas")?;
    // The move's request is slow, so the click waits behind it.
    let move_and_click = || {
        v.hold_requests()?;
        v.page.evaluate("sentInput.length = 0")?;
        v.mouse("mouseMoved", x, y, false)?;
        v.mouse("mousePressed", x, y, true)?;
        v.mouse("mouseReleased", x, y, false)
    };
    v.page.evaluate("Object.defineProperty(navigator, 'clipboard', {value: {readText: async () => { window.clipboardRead = true; return 'b'; }}})")?;
    v.hold_key("MetaLeft", "Meta", 227, META)?;
    move_and_click()?;
    v.key("rawKeyDown", "KeyV", "v", META)?;
    v.page.wait_for("window.clipboardRead", DEADLINE)?;
    v.wait_page(0)?;
    v.go_on()?;
    // Win alone would open Start: a Ctrl tap first.
    expect_sent(v, &["left undefined", "left true", "left false", "224 true", "224 false", "227 false", "5 true", "5 false"])?;
    v.key("keyUp", "MetaLeft", "Meta", 0)?;
    v.expect_keys(&[(224, true), (224, false), (227, false), (5, true), (5, false)])?;

    v.page.evaluate("answeredInput = 0")?;
    v.hold_key("ControlLeft", "Control", 224, CTRL)?;
    move_and_click()?;
    v.leave_window()?;
    v.go_on()?;
    // The button is released once more: the page cannot know yet that the host has the first.
    expect_sent(v, &["left undefined", "left true", "left false", "left false", "224 false"])
}

fn idle_lock_during_text(v: &Viewer) -> Result<(), String> {
    // Six requests of a second each: more than the idle time and the wait before the lock.
    v.page.evaluate(
        "(() => { const real = window.fetch; window.answered = 0; window.fetch = async (url, init) => { \
         if (url === '/kvm/keyboard') await new Promise(done => setTimeout(done, 1000)); \
         const response = await real(url, init); \
         if (url === '/kvm/keyboard') answered++; \
         return response; }; })()",
    )?;
    send_text(v, &"a".repeat(1200))?;
    v.page.evaluate(LOCK_SOON)?;
    v.page.wait_for("document.body.dataset.locked === '1'", 2 * DEADLINE)?;
    if v.page.evaluate("answered")? != 6 {
        return Err("the page locked in the middle of a text".into());
    }
    Ok(())
}

fn reload_with_second_press(v: &Viewer) -> Result<(), String> {
    v.hold_key("KeyA", "a", 4, 0)?;
    v.hold_requests()?;
    v.key("keyUp", "KeyA", "a", 0)?;
    v.key("rawKeyDown", "KeyA", "a", 0)?;
    // The first release arrives, the second press stays on its way.
    v.page.evaluate("const first = goOn; void 0")?;
    v.hold_requests()?;
    v.page.evaluate("first()")?;
    v.page.wait_for("sentInput.length === 3", DEADLINE)?;
    v.key("keyUp", "KeyA", "a", 0)?;
    v.page.call("Page.reload", json!({}))?;
    v.expect_keys(&[(4, false), (4, false)])
}

/// The lock screen comes although a request has no answer.
fn expect_idle_lock(v: &Viewer) -> Result<(), String> {
    v.page.evaluate(LOCK_SOON)?;
    v.page.wait_for("document.body.dataset.locked === '1'", DEADLINE)
}

fn expect_no_stream(v: &Viewer) -> Result<(), String> {
    v.page.wait_for("fetch('/test/screen-streams').then(r => r.json()).then(n => n === 0)", DEADLINE)
}

fn idle_lock_with_hung_move(v: &Viewer) -> Result<(), String> {
    let (x, y) = v.center("screen-canvas")?;
    v.hold_requests()?;
    v.mouse("mouseMoved", x, y, false)?;
    v.page.wait_for("sentInput.length === 1", DEADLINE)?;
    expect_idle_lock(v)?;
    expect_no_stream(v)
}

fn idle_lock_with_hung_key(v: &Viewer) -> Result<(), String> {
    v.key("rawKeyDown", "ControlLeft", "Control", CTRL)?;
    v.expect_keys(&[(224, true)])?;
    v.hold_requests()?;
    v.key("rawKeyDown", "KeyA", "a", 0)?;
    expect_idle_lock(v)?;
    // The network is back: the keys are released behind the lock screen, before the session ends.
    v.go_on()?;
    v.expect_keys(&[(4, true), (4, false), (224, false)])?;
    expect_no_stream(v)?;
    v.page.wait_for("fetch('/kvm/info').then(r => r.status === 401)", DEADLINE)
}

fn full_screen(v: &Viewer) -> Result<(), String> {
    v.page.evaluate("Object.defineProperty(navigator, 'keyboard', {value: {lock: async () => { window.keyboardLocked = !!document.fullscreenElement; }}})")?;
    let (x, y) = v.center("fullscreen-toggle")?;
    v.mouse("mousePressed", x, y, true)?;
    v.mouse("mouseReleased", x, y, false)?;
    v.page.wait_for("window.keyboardLocked === true", DEADLINE)
}

fn phone_keyboard(v: &Viewer) -> Result<(), String> {
    let layout = "['screen-canvas', 'key-panel'].map(id => JSON.stringify(document.getElementById(id).getBoundingClientRect())).join()";
    let before = v.page.evaluate(layout)?;
    v.open_phone_keyboard()?;
    if v.page.evaluate(layout)? != before {
        return Err("the phone keyboard's field moved the layout".into());
    }

    // A keyboard that inserts characters.
    v.insert_text("a")?;
    v.expect_keys(&[(4, true), (4, false)])?;
    // A real one, whose key codes stay on this side.
    v.page.call("Input.dispatchKeyEvent", json!({"type": "keyDown", "code": "KeyB", "key": "b", "text": "b"}))?;
    v.key("keyUp", "KeyB", "b", 0)?;
    v.expect_keys(&[(5, true), (5, false)])?;
    // One that composes words, and changes its mind.
    for text in ["h", "he", "ha"] {
        v.compose(text)?;
    }
    v.insert_text("hat ")?;
    v.expect_keys(&[
        (11, true),
        (11, false),
        (8, true),
        (8, false),
        (42, true),
        (42, false),
        (4, true),
        (4, false),
        (23, true),
        (23, false),
        (44, true),
        (44, false),
    ])?;
    // Backspace and Enter, in a field that is empty by now.
    v.page.call("Input.dispatchKeyEvent", json!({"type": "rawKeyDown", "key": "Backspace", "windowsVirtualKeyCode": 8, "commands": ["deleteBackward"]}))?;
    v.page.call("Input.dispatchKeyEvent", json!({"type": "keyDown", "key": "Enter", "windowsVirtualKeyCode": 13, "text": "\r"}))?;
    v.expect_keys(&[(42, true), (42, false), (40, true), (40, false)])?;

    // A key of the panel leaves the keyboard open and holds for what it types.
    v.tap_key("ControlLeft:toggle")?;
    v.expect_keys(&[(224, true)])?;
    v.insert_text("c")?;
    v.expect_keys(&[(6, true), (6, false)])?;
    v.tap_key("ControlLeft:toggle")?;
    v.expect_keys(&[(224, false)])?;
    v.page.wait_for("document.activeElement.id === 'phoneKeyboard'", DEADLINE)?;

    v.tap("softKeyboardButton")?;
    v.page.wait_for("document.activeElement.id === 'screen-canvas'", DEADLINE)
}

fn phone_shortcut(v: &Viewer) -> Result<(), String> {
    v.page.wait_for("document.getElementById('caps-lock').classList.contains('locked')", DEADLINE)?;
    v.open_phone_keyboard()?;
    v.insert_text("c")?;
    v.expect_keys(&[(225, true), (6, true), (6, false), (225, false)])?;
    // Ctrl+C, not Ctrl+Shift+C.
    v.tap_key("ControlLeft:toggle")?;
    v.expect_keys(&[(224, true)])?;
    v.insert_text("c")?;
    v.expect_keys(&[(6, true), (6, false)])
}

fn phone_correction(v: &Viewer) -> Result<(), String> {
    let teh = [(23, true), (23, false), (8, true), (8, false), (11, true), (11, false)];
    v.open_phone_keyboard()?;
    v.compose("teh")?;
    v.expect_keys(&teh)?;
    v.tap("screen-canvas")?;
    v.expect_mouse(&[json!({"left": true}), json!({"left": false})])?;
    // The word stays as it is where it was typed: only the space is new.
    v.insert_text("the ")?;
    v.expect_keys(&[(44, true), (44, false)])?;

    // A key of the panel moves the cursor too (here, into the Start menu).
    v.compose("teh")?;
    v.expect_keys(&teh)?;
    v.tap_key("MetaLeft")?;
    v.expect_keys(&[(227, true), (227, false)])?;
    v.compose("the")?;
    v.compose("thex")?;
    v.expect_keys(&[(27, true), (27, false)])?;

    // Backspace deletes at the new place, a correction that shortens the word does not.
    v.insert_text("thex ")?;
    v.expect_keys(&[(44, true), (44, false)])?;
    v.compose("tee")?;
    v.expect_keys(&[(23, true), (23, false), (8, true), (8, false), (8, true), (8, false)])?;
    v.tap("screen-canvas")?;
    v.expect_mouse(&[json!({"left": true}), json!({"left": false})])?;
    v.compose("te")?;
    v.expect_keys(&[(42, true), (42, false)])?;
    v.tap("screen-canvas")?;
    v.expect_mouse(&[json!({"left": true}), json!({"left": false})])?;
    v.insert_text("t")?;
    v.insert_text(" ")?;
    v.expect_keys(&[(44, true), (44, false)])
}

fn three_finger_tap(v: &Viewer) -> Result<(), String> {
    let (x, y) = v.center("screen-canvas")?;
    for focused in ["phoneKeyboard", "screen-canvas"] {
        v.touch("touchStart", &[(x - 40.0, y), (x, y), (x + 40.0, y)])?;
        v.touch("touchEnd", &[])?;
        v.page.wait_for(&format!("document.activeElement.id === '{focused}'"), DEADLINE)?;
    }
    v.wait_page(900)?;
    v.expect_mouse(&[])
}

fn touch_gestures(v: &Viewer) -> Result<(), String> {
    let (x, y) = v.center("screen-canvas")?;
    // A pinch longer than a long press, then a touch the system takes: no right click.
    v.touch("touchStart", &[(x - 30.0, y)])?;
    v.touch("touchStart", &[(x - 30.0, y), (x + 30.0, y)])?;
    v.touch("touchMove", &[(x - 60.0, y), (x + 60.0, y)])?;
    v.wait_page(900)?;
    v.touch("touchEnd", &[])?;
    v.touch("touchStart", &[(x, y)])?;
    v.touch("touchCancel", &[])?;
    v.wait_page(900)?;
    v.expect_mouse(&[])?;

    // Tap and drag, taken by the system: the button goes up.
    v.touch("touchStart", &[(x, y)])?;
    v.touch("touchEnd", &[])?;
    v.touch("touchStart", &[(x, y)])?;
    v.touch("touchCancel", &[])?;
    v.expect_mouse(&[json!({"left": true}), json!({"left": false})])?;

    // Slides past the right edge, then back: the pointer leaves the edge at once. (Chrome holds
    // back the first small move, and the first one the page gets only sets where the finger is.)
    let [left, _, width, _] = v.rect("screen-canvas")?;
    v.touch("touchStart", &[(x, y)])?;
    let edge = (left + width).floor() - 2.0;
    for touch_x in [x + 30.0, x + 60.0, edge] {
        v.touch("touchMove", &[(touch_x, y)])?;
    }
    v.touch("touchEnd", &[])?;
    v.touch("touchStart", &[(x, y)])?;
    for touch_x in [x + 30.0, x + 60.0, edge, edge - 39.0] {
        v.touch("touchMove", &[(touch_x, y)])?;
    }
    v.touch("touchEnd", &[])?;
    let back = 1919 - (39.0 / width * 1920.0_f64).round() as i64;
    let deadline = Instant::now() + DEADLINE;
    loop {
        let last = v.state.input("/kvm/pointer", "events").pop();
        if last.as_ref().is_some_and(|e| e["x"] == back) {
            return Ok(());
        }
        if Instant::now() > deadline {
            return Err(format!("the pointer ended at {}, not x {back}", json!(last)));
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}
