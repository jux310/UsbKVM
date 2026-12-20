//! The check that keeps the host's main screen on UsbKVM (`usbkvm::mirror`), on the fakes.

use std::sync::Arc;
use std::time::Duration;

use usbkvm::app::{App, Config, Parts};
use usbkvm::backend::{HidFunction, HostDriver, Rect};
use usbkvm::fake::{FakeHid, FakeScreen, FakeStats, FakeUsb, FakeVideo};
use usbkvm::mirror::{self, Timing};

const WINDOWS: HostDriver = HostDriver { edid_index: Some(0x10a1), key: Some(1) };

struct Host {
    app: Arc<App>,
    screen: Arc<FakeScreen>,
    hid: Arc<FakeHid>,
    usb: Arc<FakeUsb>,
}

/// `shows_pointer`: the fake host draws the absolute pointer on UsbKVM's screen (Duplicate),
/// or not (Extend: the pointer is on the main display).
fn host(shows_pointer: bool, driver: HostDriver) -> Host {
    let screen = Arc::new(FakeScreen::new(320, 180));
    screen.fill(Rect { x: 0, y: 0, width: 320, height: 180 }, 0x8410);
    let hid = Arc::new(if shows_pointer { FakeHid::with_screen(screen.clone()) } else { FakeHid::new() });
    let usb = Arc::new(FakeUsb::configured());
    usb.set_host_driver(driver);
    let stats = Arc::new(FakeStats::default());
    let video = Arc::new(FakeVideo::new(screen.clone(), stats.clone()));
    let app = App::new(Config::default(), Parts { screen: screen.clone(), video, hid: hid.clone(), usb: usb.clone(), stats });
    Host { app, screen, hid, usb }
}

fn timing() -> Timing {
    Timing {
        tick: Duration::from_millis(5),
        settle: Duration::from_millis(20),
        after_switch: Duration::from_millis(20),
        pointer: Duration::from_millis(5),
        key_gap: Duration::from_millis(2),
        quiet: Duration::from_millis(30),
    }
}

/// Runs the check until the host got what `done` wants (at most 20 s), then a little longer
/// so that anything more would show, and returns the keyboard and absolute mouse reports.
async fn run(host: &Host, done: impl Fn(&[Vec<u8>], &[Vec<u8>]) -> bool) -> (Vec<Vec<u8>>, Vec<Vec<u8>>) {
    let task = tokio::spawn(mirror::supervise(host.app.clone(), timing()));
    let (mut keyboard, mut pointer) = (Vec::new(), Vec::new());
    let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
    while !done(&keyboard, &pointer) && tokio::time::Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(10)).await;
        keyboard.extend(host.hid.take(HidFunction::Keyboard));
        pointer.extend(host.hid.take(HidFunction::AbsoluteMouse));
    }
    tokio::time::sleep(Duration::from_millis(300)).await;
    task.abort();
    keyboard.extend(host.hid.take(HidFunction::Keyboard));
    pointer.extend(host.hid.take(HidFunction::AbsoluteMouse));
    (keyboard, pointer)
}

/// Runs the check for many times its settle time, for hosts that should get nothing.
async fn run_idle(host: &Host) -> (Vec<Vec<u8>>, Vec<Vec<u8>>) {
    let task = tokio::spawn(mirror::supervise(host.app.clone(), timing()));
    tokio::time::sleep(Duration::from_millis(500)).await;
    task.abort();
    (host.hid.take(HidFunction::Keyboard), host.hid.take(HidFunction::AbsoluteMouse))
}

/// The Win+P presses among keyboard reports (left GUI held, P down).
fn win_p_presses(keyboard: &[Vec<u8>]) -> usize {
    keyboard.iter().filter(|r| r[..] == [0x08, 0, 0x13, 0, 0, 0, 0, 0]).count()
}

#[tokio::test]
async fn a_duplicated_display_is_left_as_it_is() {
    let host = host(true, WINDOWS);
    let (keyboard, pointer) = run(&host, |_, pointer| pointer.len() >= 2).await;
    assert!(keyboard.is_empty(), "{keyboard:?}");
    // Two probe moves, once per session.
    assert_eq!(pointer.len(), 2);
}

#[tokio::test]
async fn an_extended_display_gets_win_p_home_down_enter_esc() {
    let host = host(false, WINDOWS);
    let (keyboard, pointer) = run(&host, |keyboard, pointer| win_p_presses(keyboard) == 3 && pointer.len() >= 8).await;
    // The pointer never shows, so it gives up after three switches (and a probe after each).
    assert_eq!(win_p_presses(&keyboard), 3);
    assert_eq!(pointer.len(), 2 * 4);
    let first: Vec<&[u8]> = keyboard.iter().take(10).map(|r| &r[..]).collect();
    assert_eq!(
        first,
        vec![
            &[0x08, 0, 0, 0, 0, 0, 0, 0][..],
            &[0x08, 0, 0x13, 0, 0, 0, 0, 0],
            &[0x08, 0, 0, 0, 0, 0, 0, 0],
            &[0, 0, 0, 0, 0, 0, 0, 0],
            &[0, 0, 0x4A, 0, 0, 0, 0, 0],
            &[0, 0, 0, 0, 0, 0, 0, 0],
            &[0, 0, 0x51, 0, 0, 0, 0, 0],
            &[0, 0, 0, 0, 0, 0, 0, 0],
            &[0, 0, 0x28, 0, 0, 0, 0, 0],
            &[0, 0, 0, 0, 0, 0, 0, 0],
        ]
    );
    assert_eq!(keyboard[10..12], [vec![0, 0, 0x29, 0, 0, 0, 0, 0], vec![0, 0, 0, 0, 0, 0, 0, 0]]);
}

#[tokio::test]
async fn a_black_frame_gets_ctrl_twice_first_and_one_switch_only() {
    // The lock screen of an extended desktop: the frame is all black.
    let host = host(false, WINDOWS);
    host.screen.fill(Rect { x: 0, y: 0, width: 320, height: 180 }, 0);
    let (keyboard, pointer) = run(&host, |keyboard, pointer| win_p_presses(keyboard) == 1 && pointer.len() >= 4).await;
    // One switch (Enter could reach the password box), and the probe after it.
    assert_eq!(win_p_presses(&keyboard), 1);
    assert_eq!(pointer.len(), 2 * 2);
    // Left Ctrl down and up, twice, then the switch.
    let ctrl = [vec![0x01, 0, 0, 0, 0, 0, 0, 0], vec![0, 0, 0, 0, 0, 0, 0, 0]];
    assert_eq!(keyboard[..4], [ctrl.clone(), ctrl].concat()[..]);
    assert_eq!(keyboard[4..6], [vec![0x08, 0, 0, 0, 0, 0, 0, 0], vec![0x08, 0, 0x13, 0, 0, 0, 0, 0]]);
    assert_eq!(keyboard.len(), 4 + 12);
}

#[tokio::test]
async fn the_display_going_off_and_on_does_not_allow_another_switch_on_a_black_frame() {
    // A switch that did not take: Windows turns the display off and on, the frame stays black.
    let host = host(false, WINDOWS);
    host.screen.fill(Rect { x: 0, y: 0, width: 320, height: 180 }, 0);
    let usb = host.usb.clone();
    let hid = host.hid.clone();
    let task = tokio::spawn(mirror::supervise(host.app.clone(), timing()));
    let mut keyboard = Vec::new();
    while win_p_presses(&keyboard) == 0 {
        tokio::time::sleep(Duration::from_millis(5)).await;
        keyboard.extend(hid.take(HidFunction::Keyboard));
    }
    // The probe after the switch, then nothing more.
    tokio::time::sleep(Duration::from_millis(300)).await;
    hid.take(HidFunction::AbsoluteMouse);
    usb.set_display_enabled(false);
    tokio::time::sleep(Duration::from_millis(50)).await;
    usb.set_display_enabled(true);
    tokio::time::sleep(Duration::from_millis(500)).await;
    task.abort();
    keyboard.extend(hid.take(HidFunction::Keyboard));
    assert_eq!(win_p_presses(&keyboard), 1);
    // But the display coming back on is checked again.
    assert_eq!(hid.take(HidFunction::AbsoluteMouse).len(), 2);
}

#[tokio::test]
async fn a_moving_screen_is_not_probed() {
    // A screen saver: the frame changes all the time, so the screen is never still.
    let host = host(false, WINDOWS);
    let screen = host.screen.clone();
    let animation = tokio::spawn(async move {
        let mut i = 0u32;
        loop {
            screen.fill(Rect { x: (i * 7) % 300, y: (i * 3) % 160, width: 20, height: 20 }, (i % 0xFFFF) as u16 | 1);
            i = i.wrapping_add(1);
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    });
    let (keyboard, pointer) = run_idle(&host).await;
    animation.abort();
    assert!(keyboard.is_empty() && pointer.is_empty());
}

#[tokio::test]
async fn a_large_redraw_at_the_probe_is_not_taken_for_the_cursor() {
    let host = host(false, WINDOWS);
    // The whole screen redraws at each pointer move (a screen saver ending): neither shown
    // nor hidden, so no switch.
    let screen = host.screen.clone();
    let hid = host.hid.clone();
    let redraw = tokio::spawn(async move {
        loop {
            if !hid.take(HidFunction::AbsoluteMouse).is_empty() {
                screen.fill(Rect { x: 0, y: 0, width: 320, height: 180 }, 0x0841);
                screen.fill(Rect { x: 0, y: 0, width: 320, height: 180 }, 0x8410);
            }
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    });
    let (keyboard, _) = run_idle(&host).await;
    redraw.abort();
    assert!(keyboard.is_empty(), "{keyboard:?}");
}

#[tokio::test]
async fn other_drivers_and_a_disabled_display_are_left_alone() {
    let linux = host(false, HostDriver { edid_index: Some(0xa1), key: Some(1) });
    let (keyboard, pointer) = run_idle(&linux).await;
    assert!(keyboard.is_empty() && pointer.is_empty());

    let off = host(false, WINDOWS);
    off.usb.set_display_enabled(false);
    let (keyboard, pointer) = run_idle(&off).await;
    assert!(keyboard.is_empty() && pointer.is_empty());
}
