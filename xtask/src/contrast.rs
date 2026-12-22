//! `cargo xtask contrast`: builds the web UI with the `contrast-probe` feature
//! (`crates/webui/src/probe.rs`) into `target/contrast`, serves it with a mock of the
//! `/kvm/*` API, opens each view and state in headless Chrome and fails when a text is under
//! 4.5:1 (3:1 when large) or a field, select or switch is under 3:1 against what surrounds it.
//! Then it checks how the page behaves when streams end, tabs hide or requests fail
//! (`behavior.rs`), and the requests that keys, mouse and touches send (`input.rs`).
//! `--dist DIR` checks an already built web UI with the probe instead.
//! `--screenshots DIR` also saves the desktop, phone and settings views as PNGs.
//!
//! Chrome: `CHROME`, else Google Chrome or Chromium where they usually are.

mod behavior;
mod chrome;
mod input;
mod mock;

use std::path::{Path, PathBuf};
use std::time::Duration;

use base64::prelude::*;
use serde_json::{Value, json};

use crate::{Res, repo, web};
use chrome::{Browser, Page};
use mock::State;

struct View {
    name: &'static str,
    usb: bool,
    video_fails: bool,
    agents_paused: bool,
    password_set: bool,
    /// Served over the setup network: the setup page instead of the viewer.
    setup: bool,
    phone: bool,
    replug_allowed: bool,
    /// Saved settings, in the URL hash.
    settings: Value,
    /// A script run once the page is ready (a click), if any.
    act: Option<String>,
}

fn view(name: &'static str) -> View {
    View {
        name,
        usb: true,
        video_fails: false,
        agents_paused: false,
        password_set: false,
        setup: false,
        phone: false,
        replug_allowed: false,
        settings: json!({"showToolPanel": true}),
        act: None,
    }
}

/// Locks the page after 2 s without input (the select offers minutes).
const IDLE_SOON: &str = "const s = document.getElementById('idle-lock-select'); s.add(new Option('2 seconds', '2')); \
                         s.value = '2'; s.dispatchEvent(new Event('change'))";

/// The screen streams the mock has open, then `test` on that number (a promise for `wait_for`).
fn screen_streams(test: &str) -> String {
    format!("fetch('/test/screen-streams').then(r => r.json()).then(n => {test})")
}

fn click(label: &str) -> String {
    format!("document.querySelector('button[aria-label=\"{label}\"]').click()")
}

fn open_menu(label: &str, id: &str) -> String {
    format!("{}; if (!document.getElementById('{id}').classList.contains('open')) throw Error('menu did not open')", click(label))
}

fn open_settings(section: &str) -> String {
    format!(
        "{}; document.querySelector('[aria-controls=settings-{section}]').click(); \
         if (!settingsDrawer.open || document.querySelectorAll('.settings-section:not(.hidden)').length !== 1 || \
         document.getElementById('settings-{section}').classList.contains('hidden')) throw Error('settings section did not open')",
        click("Settings")
    )
}

fn views() -> Vec<View> {
    let mut views = vec![
        view("main"),
        View {
            act: Some(
                "const screen = document.getElementById('screen-canvas'); \
                 const fit = (toolbar) => { \
                   const bar = document.getElementById('tool-panel').offsetHeight; \
                   const r = screen.getBoundingClientRect(); \
                   if (bar !== toolbar || Math.abs(r.height - (innerHeight - toolbar)) > 1 || \
                       Math.abs(r.width - r.height * 16 / 9) > 1) throw Error('video does not fill the available space'); \
                 }; \
                 fit(40); consoleMenuButton.click(); hideToolbarButton.click(); fit(0); \
                 toolbarHandle.click(); fit(40); \
                 if (consoleMenu.classList.contains('open')) throw Error('More options stayed open')"
                    .into(),
            ),
            ..view("wide desktop")
        },
        View {
            act: Some(
                open_menu("Paste text", "pasteButton-menu")
                    + "; const input = document.getElementById('type-text'); \
                        input.value = 'Hello'; input.dispatchEvent(new Event('input')); \
                        if (document.getElementById('type-text-send').disabled) throw Error('cannot send text')",
            ),
            ..view("paste text")
        },
        View { settings: json!({"showToolPanel": true, "keyPanelOpen": false}), act: Some(click("Virtual keyboard")), ..view("virtual keyboard") },
        View { act: Some(open_menu("AI agents", "agentsButton-menu")), ..view("agents menu") },
        View { act: Some(open_menu("Connection stats", "statsButton-menu")), ..view("connection stats") },
        View { usb: false, ..view("USB disconnected") },
        View { video_fails: true, ..view("no video") },
        View { settings: json!({"showToolPanel": false, "keyPanelStyle": "slim", "keyPanelSide": "bottom"}), ..view("hidden toolbar, slim keys") },
        View { agents_paused: true, ..view("agents paused") },
        View {
            act: Some(
                "const n = document.createElement('div'); n.className = 'notice notice-error'; \
                 n.textContent = 'Nothing sent: the remote layout cannot type \u{e9}'; noticeArea.appendChild(n)"
                    .into(),
            ),
            ..view("notice")
        },
        View {
            act: Some(
                open_settings("mouse")
                    + "; document.getElementById('send-pointer').click(); \
                       if (document.getElementById('send-pointer').checked) throw Error('mouse input did not turn off')",
            ),
            ..view("settings, HID off")
        },
        View {
            act: Some(
                open_settings("general")
                    + "; const theme = document.getElementById('theme-select'); \
                       theme.value = matchMedia('(prefers-color-scheme: dark)').matches ? 'light' : 'dark'; \
                       theme.dispatchEvent(new Event('change')); \
                       if (getComputedStyle(document.documentElement).colorScheme !== theme.value) throw Error('theme did not change')",
            ),
            ..view("theme override")
        },
        View {
            act: Some(
                open_settings("advanced")
                    + "; if (document.getElementById('usb-detach').disabled || \
                       usbReplugControls.classList.contains('hidden')) throw Error('USB re-plug controls missing')",
            ),
            replug_allowed: true,
            ..view("settings, re-plug enabled")
        },
        View {
            act: Some(
                open_menu("More options", "consoleMenu") + "; if (!logoutButton.classList.contains('hidden')) throw Error('logout offered without a password')",
            ),
            ..view("session menu")
        },
        View {
            password_set: true,
            act: Some(open_menu("More options", "consoleMenu") + "; if (logoutButton.classList.contains('hidden')) throw Error('logout action missing')"),
            ..view("logout")
        },
        View { password_set: true, act: Some(open_settings("access")), ..view("settings, password set") },
        View { phone: true, settings: json!({}), ..view("phone") },
        View {
            phone: true,
            act: Some(
                "const r = document.getElementById('screen-canvas').getBoundingClientRect(); \
                 if (Math.abs(r.height - (innerHeight - document.getElementById('tool-panel').offsetHeight)) > 1) \
                   throw Error('docked keys leave too little space for video')"
                    .into(),
            ),
            ..view("short phone")
        },
        View { phone: true, agents_paused: true, ..view("small phone") },
        View { phone: true, ..view("compact landscape keyboard") },
        View {
            phone: true,
            settings: json!({"keyPanelVisible": true, "keyPanelSide": "left", "keyPanelStyle": "slim", "keyPanelOffset": 400}),
            ..view("keyboard, short side slim")
        },
        View {
            phone: true,
            settings: json!({"keyPanelVisible": true, "keyPanelSide": "right", "keyPanelStyle": "squares", "keyPanelOffset": 400}),
            ..view("keyboard, short side squares")
        },
        View {
            phone: true,
            settings: json!({"keyPanelVisible": true, "keyPanelSide": "left", "keyPanelStyle": "slim", "keyPanelOffset": 400}),
            ..view("keyboard, medium side slim")
        },
        View {
            settings: json!({"keyPanelVisible": true, "keyPanelSide": "left", "keyPanelStyle": "slim"}),
            act: Some(
                "const area = document.getElementById('key-panel-area'); \
                 const panel = document.getElementById('key-panel').getBoundingClientRect(); \
                 const screen = document.getElementById('screen-canvas').getBoundingClientRect(); \
                 if (!area.classList.contains('fixed') || panel.right > screen.left + 1) throw Error('slim keyboard covers the video');"
                    .into(),
            ),
            ..view("keyboard, slim beside video")
        },
        View { phone: true, settings: json!({"keyPanelVisible": true, "keyPanelOpen": false}), ..view("keyboard, phone dock saved closed") },
        collapsed_keyboard("collapsed keyboard, slim right", "right", "slim"),
        collapsed_keyboard("collapsed keyboard, slim top", "top", "slim"),
        collapsed_keyboard("collapsed keyboard, squares top", "top", "squares"),
        collapsed_keyboard("collapsed keyboard, squares bottom", "bottom", "squares"),
        View { phone: true, act: Some(open_menu("Paste text", "pasteButton-menu")), ..view("phone, paste") },
        View { phone: true, act: Some(open_settings("video")), ..view("phone, settings") },
        View {
            act: Some(
                "document.body.setAttribute('data-locked', '1'); lockScreen.classList.remove('hidden'); \
                 lockError.textContent = 'Wrong password'"
                    .into(),
            ),
            ..view("lock screen")
        },
        View { act: Some(IDLE_SOON.into()), ..view("idle lock") },
        View { password_set: true, act: Some(IDLE_SOON.into()), ..view("idle lock, password") },
        View { setup: true, phone: true, act: Some("document.querySelector('.setup-network').click()".into()), ..view("setup page") },
        View { setup: true, phone: true, act: Some(setup_result("busy", "Trying Studio", "This takes up to a minute.")), ..view("setup, trying") },
        View {
            setup: true,
            phone: true,
            act: Some(setup_result("ok", "Connected to Studio", "Join Studio on this device and open http://usbkvm.local.")),
            ..view("setup, joined")
        },
        View {
            setup: true,
            phone: true,
            act: Some(setup_result("error", "The Pi could not join Studio (the password was not accepted) and forgot it", "Check the password and try again.")),
            ..view("setup, failed")
        },
    ];
    for section in ["general", "mouse", "keyboard", "video", "network", "access", "advanced"] {
        views.push(View { act: Some(open_settings(section)), ..view(section) });
    }
    views
}

/// A script showing the setup page's result box as setup.rs fills it.
fn setup_result(kind: &str, title: &str, detail: &str) -> String {
    format!(
        "(() => {{ const r = document.getElementById('setupResult'); r.className = 'setup-result setup-result-{kind}'; \
         r.innerHTML = '<div class=\"setup-result-title\">{title}</div><div class=\"setup-result-detail\">{detail}</div>'; }})()"
    )
}

/// `encodeURIComponent`.
fn encode_uri_component(s: &str) -> String {
    s.bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'!' | b'~' | b'*' | b'\'' | b'(' | b')' => (b as char).to_string(),
            _ => format!("%{b:02X}"),
        })
        .collect()
}

/// A collapsed keys panel over the video (480 x 320): the grip within 16px of its edge and the
/// hidden keys out of the way of the video.
fn collapsed_keyboard(name: &'static str, side: &str, style: &str) -> View {
    View {
        phone: true,
        settings: json!({"keyPanelVisible": true, "keyPanelOpen": false, "keyPanelSide": side, "keyPanelStyle": style}),
        act: Some(format!(
            "(async () => {{ const panel = document.getElementById('key-panel'), area = document.getElementById('key-panel-area'); \
               await Promise.all(panel.getAnimations({{subtree: true}}).map(a => a.finished)); \
               if (!area.classList.contains('closed') || area.classList.contains('fixed')) throw Error('not collapsed over the video: ' + area.className); \
               const a = area.getBoundingClientRect(), g = document.getElementById('key-panel-grip').getBoundingClientRect(); \
               const gap = {{left: g.left - a.left, right: a.right - g.right, top: g.top - a.top, bottom: a.bottom - g.bottom}}['{side}']; \
               if (!(gap >= 0 && gap <= 16)) throw Error('collapsed grip is ' + gap + 'px from the {side} edge: ' + JSON.stringify(g)); \
               const hit = document.elementFromPoint(a.x + a.width / 2, a.y + a.height / 2); \
               if (panel.contains(hit) && !document.getElementById('key-panel-grip').contains(hit)) throw Error('the collapsed panel covers the video'); }})()"
        )),
        ..view(name)
    }
}

fn check_keyboard(page: &Page, phone: bool, needs_grip: bool) -> Result<(), String> {
    let count = if phone { 12 } else { 11 };
    page.wait_for("!document.getElementById('key-panel').getAnimations().some(a => a.playState === 'running')", Duration::from_secs(15))?;
    page.evaluate(&format!(
        "(() => {{ const keys = [...document.querySelectorAll('#key-panel .overlay-buttons .key')]\
             .filter(key => key.checkVisibility({{visibilityProperty: true}})); \
           if (keys.length !== {count}) throw Error('keyboard keys are not directly visible: ' + keys.length); \
           const grip = document.getElementById('key-panel-grip'); \
           if (grip.checkVisibility({{visibilityProperty: true}})) keys.push(grip); \
           else if ({needs_grip}) throw Error('keyboard grip is hidden'); \
           for (const key of keys) {{ \
             const r = key.getBoundingClientRect(); \
             if (r.left < 0 || r.right > innerWidth || r.top < 0 || r.bottom > innerHeight || key.scrollWidth > key.clientWidth + 1 || \
                 !key.contains(document.elementFromPoint(r.x + r.width / 2, r.y + r.height / 2))) throw Error('keyboard control does not fit: ' + (key.id || key.textContent) + ' ' + JSON.stringify(r)); \
           }} }})()"
    ))?;
    Ok(())
}

fn check(page: &Page, origin: &str, view: &View) -> Result<Vec<Value>, String> {
    let url = format!("{origin}/kvm/viewer.html#{}", encode_uri_component(&view.settings.to_string()));
    page.navigate(&url)?;
    if view.setup {
        page.wait_for("document.querySelectorAll('.setup-network').length > 0", Duration::from_secs(15))?;
    } else {
        page.wait_for("document.body.hasAttribute('data-usb-attached')", Duration::from_secs(15))?;
        let ready = if view.video_fails { "document.body.dataset.video === 'failed'" } else { "document.body.dataset.videoState === 'live'" };
        page.wait_for(ready, Duration::from_secs(20))?;
        if view.name == "network" {
            page.wait_for("wifiList.children.length > 0", Duration::from_secs(15))?;
        }
    }
    if let Some(script) = &view.act {
        page.evaluate(script)?;
    }
    match view.name {
        "idle lock" => page.wait_for(
            &format!(
                "document.body.dataset.locked === '1' && !lockScreen.classList.contains('hidden') && unlockButton.textContent === 'Resume' && \
                 lockPasswordInput.classList.contains('hidden') && {}",
                screen_streams("n === 0")
            ),
            Duration::from_secs(10),
        )?,
        "idle lock, password" => page.wait_for(
            &format!(
                "document.body.dataset.locked === '1' && !lockPasswordInput.classList.contains('hidden') && \
                 fetch('/kvm/info').then(r => r.status === 401 && {})",
                screen_streams("n === 0")
            ),
            Duration::from_secs(10),
        )?,
        _ => {}
    }
    page.evaluate(
        "(() => { const w = document.documentElement.clientWidth, h = document.documentElement.clientHeight; \
         for (const e of document.querySelectorAll('.toolbar-action, .drop.open, dialog[open], .fit-screen > canvas')) { \
           const r = e.getBoundingClientRect(); \
           if (r.width > 0 && e.checkVisibility({visibilityProperty: true}) && \
               (r.left < -1 || r.right > w + 1 || r.top < -1 || r.bottom > h + 1)) throw Error('outside viewport: ' + (e.id || e.className)); \
         } })()",
    )?;
    if view.name.starts_with("keyboard, ") || matches!(view.name, "virtual keyboard" | "phone" | "small phone" | "short phone" | "compact landscape keyboard") {
        let needs_grip = view.name.starts_with("keyboard, short side") || view.name == "keyboard, medium side slim";
        check_keyboard(page, view.phone, needs_grip)?;
    }
    if view.name == "keyboard, short side squares" {
        page.evaluate("addEventListener('resize', () => window.keysResized = true, {once: true})")?;
        page.resize((568, 421), true)?;
        page.wait_for("innerHeight === 421 && window.keysResized === true", Duration::from_secs(15))?;
        check_keyboard(page, true, true)?;
    }
    if view.name == "phone, settings" {
        for width in [320, 360, 375, 390, 393, 412, 430] {
            page.resize((width, 844), true)?;
            page.wait_for(&format!("innerWidth === {width}"), Duration::from_secs(3))?;
            page.evaluate(
                "for (const b of document.querySelectorAll('[data-settings-section]')) { const r = b.getBoundingClientRect(); \
                   if (r.left < 0 || r.right > innerWidth || !b.contains(document.elementFromPoint(r.x + r.width / 2, r.y + r.height / 2))) \
                     throw Error(b.textContent + ' is out of sight at ' + innerWidth + 'px'); }",
            )?;
        }
    }
    let report = page.evaluate("usbkvmContrast()")?;
    let report = report.as_str().ok_or("the page has no contrast probe: build it with cargo xtask web --features contrast-probe")?;
    let failures = serde_json::from_str(report).map_err(|e| format!("probe report: {e}"))?;
    if view.name == "virtual keyboard" {
        page.evaluate("performance.clearResourceTimings(); document.querySelector('#key-panel [data-vkey=\"AltLeft+Tab\"]').click()")?;
        page.wait_for(
            "document.activeElement.id === 'screen-canvas' && performance.getEntriesByName(location.origin + '/kvm/keyboard').length > 0",
            Duration::from_secs(15),
        )?;
    }
    if view.name == "idle lock" {
        let before_resume = page.evaluate("performance.timeOrigin")?;
        page.evaluate("unlockButton.click()")?;
        page.wait_for(
            &format!(
                "performance.timeOrigin !== {before_resume} && document.body.dataset.videoState === 'live' && !document.body.dataset.locked && {}",
                screen_streams("n === 1")
            ),
            Duration::from_secs(10),
        )?;
    }
    if view.name == "logout" {
        let before_logout = page.evaluate("performance.timeOrigin")?;
        page.evaluate("logoutButton.click()")?;
        page.wait_for(
            &format!("performance.timeOrigin !== {before_logout} && document.body.dataset.locked === '1' && !lockScreen.classList.contains('hidden')"),
            Duration::from_secs(10),
        )?;
    }
    Ok(failures)
}

fn screenshot(page: &Page, dir: Option<&Path>, name: &str, theme: &str) -> Res<()> {
    let file = match (name, theme) {
        ("main", "light") => "desktop.png",
        ("phone", "dark") => "phone.png",
        ("network", "light") => "settings.png",
        _ => return Ok(()),
    };
    if let Some(dir) = dir {
        page.screenshot(&dir.join(file))?;
    }
    Ok(())
}

pub fn run(args: &[String]) -> Res<()> {
    let (mut dist, mut screenshots) = (None, None);
    let mut args = args.iter();
    while let Some(flag) = args.next() {
        let value = || format!("{flag} needs a directory");
        match flag.as_str() {
            "--dist" => dist = Some(PathBuf::from(args.next().ok_or_else(value)?)),
            "--screenshots" => screenshots = Some(PathBuf::from(args.next().ok_or_else(value)?)),
            _ => return Err("usage: cargo xtask contrast [--dist DIR] [--screenshots DIR]".into()),
        }
    }
    let dist = if let Some(dir) = dist {
        dir
    } else {
        let dir = repo().join("target/contrast");
        web::build("contrast-probe", Some(dir.clone()))?;
        dir
    };
    if let Some(dir) = &screenshots {
        std::fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    }

    let state = State::new();
    let browser = Browser::launch()?;
    let page = browser.new_page((100, 100), false, "light")?;
    let url = page.evaluate(mock::SCREEN_JPEG)?;
    page.close();
    let jpeg = url.as_str().and_then(|u| u.strip_prefix("data:image/jpeg;base64,")).ok_or("Chrome gave no JPEG")?;
    let origin = mock::serve(dist, state.clone(), BASE64_STANDARD.decode(jpeg).map_err(|e| e.to_string())?)?;
    let mut failures = 0;
    let views = views();
    for theme in ["light", "dark"] {
        for view in &views {
            state.set(view.usb, view.video_fails, view.agents_paused, view.password_set, view.setup, view.replug_allowed);
            let size = match view.name {
                "small phone" => (320, 568),
                "short phone" => (568, 320),
                "compact landscape keyboard" => (480, 320),
                name if name.starts_with("collapsed keyboard, ") => (480, 320),
                "keyboard, short side slim" | "keyboard, short side squares" => (568, 320),
                "keyboard, medium side slim" => (568, 520),
                "keyboard, slim beside video" => (1440, 720),
                "wide desktop" => (1920, 960),
                _ if view.phone => (390, 844),
                _ => (1280, 832),
            };
            let page = browser.new_page(size, view.phone, theme)?;
            let result = check(&page, &origin, view).and_then(|failures| {
                screenshot(&page, screenshots.as_deref(), view.name, theme)?;
                Ok(failures)
            });
            page.close();
            for failure in result.map_err(|e| format!("{theme}, {}: {e}", view.name))? {
                failures += 1;
                let text = failure["text"].as_str().filter(|t| !t.is_empty()).map(|t| format!(" \"{t}\"")).unwrap_or_default();
                println!(
                    "{theme}, {}: {} {}{text} at {}:1",
                    view.name,
                    failure["kind"].as_str().unwrap_or("?"),
                    failure["el"].as_str().unwrap_or("?"),
                    failure["ratio"]
                );
            }
        }
    }
    if failures > 0 {
        return Err(format!("{failures} contrast failures"));
    }
    let behaviors = behavior::check_all(&browser, &origin, &state)?;
    let inputs = input::run(&browser, &origin, &state)?;
    println!("contrast and layout ok in {} views in light and dark, {behaviors} behaviors and {inputs} input checks", views.len());
    Ok(())
}
