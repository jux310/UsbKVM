//! The check that keeps the host's main screen on UsbKVM (`usbkvm::mirror`), on the fakes and
//! on the real pipeline with nobody watching.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use usbkvm::app::{App, Config, Parts};
use usbkvm::backend::{HidFunction, HostDriver, Rect, Screen, UdcState};
use usbkvm::fake::{FakeHid, FakeScreen, FakeStats, FakeUsb, FakeVideo};
use usbkvm::hid::{KeyScan, PointerEvent, buttons};
use usbkvm::mirror::{self, Probe, Timing};
use usbkvm::pipeline::{Decoder, Pipeline};

const WINDOWS: HostDriver = HostDriver { edid_index: Some(0x10a1), key: Some(1) };

struct Host<S = FakeScreen> {
    app: Arc<App>,
    screen: Arc<S>,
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
async fn run<S>(host: &Host<S>, done: impl Fn(&[Vec<u8>], &[Vec<u8>]) -> bool) -> (Vec<Vec<u8>>, Vec<Vec<u8>>) {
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

/// Sleeps in short steps: however late the test's thread runs, the check, which shares it,
/// has its turns between them.
async fn let_run(duration: Duration) {
    const STEP: Duration = Duration::from_millis(10);
    for _ in 0..duration.div_duration_f64(STEP) as u32 {
        tokio::time::sleep(STEP).await;
    }
}

/// Waits for this many moves of the pointer (at most 20 s), then a little longer so that
/// anything more would show, and returns how many came.
async fn count_moves(hid: &FakeHid, wanted: usize) -> usize {
    let mut moves = 0;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
    while moves < wanted && tokio::time::Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(10)).await;
        moves += hid.take(HidFunction::AbsoluteMouse).len();
    }
    let_run(Duration::from_millis(300)).await;
    moves + hid.take(HidFunction::AbsoluteMouse).len()
}

/// Runs the check for many times its settle time, for hosts that should get nothing.
async fn run_idle<S>(host: &Host<S>) -> (Vec<Vec<u8>>, Vec<Vec<u8>>) {
    run_for(host, timing(), Duration::from_millis(500)).await
}

/// [`run_idle`] for a screen that never stops changing: the still time asked for is far longer
/// than a busy machine holds up the next change.
async fn run_moving<S>(host: &Host<S>) -> (Vec<Vec<u8>>, Vec<Vec<u8>>) {
    run_for(host, Timing { quiet: Duration::from_secs(2), ..timing() }, Duration::from_secs(3)).await
}

async fn run_for<S>(host: &Host<S>, timing: Timing, duration: Duration) -> (Vec<Vec<u8>>, Vec<Vec<u8>>) {
    let task = tokio::spawn(mirror::supervise(host.app.clone(), timing));
    tokio::time::sleep(duration).await;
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
    // The probes before and after the switch, then nothing more.
    assert_eq!(count_moves(&hid, 4).await, 4);
    usb.set_display_enabled(false);
    let_run(Duration::from_millis(100)).await;
    usb.set_display_enabled(true);
    // The display coming back on is checked again.
    assert_eq!(count_moves(&hid, 2).await, 2);
    task.abort();
    keyboard.extend(hid.take(HidFunction::Keyboard));
    assert_eq!(win_p_presses(&keyboard), 1);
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
    let (keyboard, pointer) = run_moving(&host).await;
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

#[tokio::test]
async fn an_agent_batch_puts_the_check_off_until_it_ends() {
    let host = host(false, WINDOWS);
    let batch = host.app.agent_lock.clone().lock_owned().await;
    let task = tokio::spawn(mirror::supervise(host.app.clone(), timing()));
    tokio::time::sleep(Duration::from_millis(200)).await;
    // The host goes away during the batch: what the check saw before it no longer holds.
    host.usb.set_display_enabled(false);
    host.usb.set_state(UdcState::NotAttached);
    drop(batch);
    tokio::time::sleep(Duration::from_millis(200)).await;
    task.abort();
    let (keyboard, pointer) = (host.hid.take(HidFunction::Keyboard), host.hid.take(HidFunction::AbsoluteMouse));
    assert!(keyboard.is_empty() && pointer.is_empty(), "{keyboard:?} {pointer:?}");
}

#[tokio::test]
async fn a_held_button_or_key_puts_the_check_off_until_its_release() {
    let host = host(true, WINDOWS);
    let hid = &host.app.hid;
    assert!(hid.send_absolute_mouse(&[PointerEvent::new(buttons::LEFT, 0, Some((10, 10)), 0, 0)], false, false).await.sent());
    host.hid.take(HidFunction::AbsoluteMouse);
    let (_, pointer) = run_idle(&host).await;
    assert!(pointer.is_empty(), "dragged: {pointer:?}");

    assert!(hid.send_keyboard(&[KeyScan::new(0xE1, true)], false).await);
    assert!(hid.send_absolute_mouse(&[PointerEvent::new(0, buttons::LEFT, None, 0, 0)], false, false).await.sent());
    host.hid.take(HidFunction::AbsoluteMouse);
    let (_, pointer) = run_idle(&host).await;
    assert!(pointer.is_empty(), "moved with Shift down: {pointer:?}");

    assert!(hid.send_keyboard(&[KeyScan::new(0xE1, false)], false).await);
    let (_, pointer) = run(&host, |_, pointer| pointer.len() >= 2).await;
    assert_eq!(pointer.len(), 2);
}

#[tokio::test]
async fn a_pointer_left_at_a_probe_point_still_shows() {
    let host = host(true, WINDOWS);
    for point in [(80, 45), (240, 135)] {
        assert!(host.app.hid.send_absolute_mouse(&[PointerEvent::new(0, 0, Some(point), 0, 0)], false, false).await.sent());
        assert_eq!(mirror::probe(&host.app, timing()).await, Probe::Shown, "{point:?}");
        assert_eq!(mirror::probe(&host.app, timing()).await, Probe::Shown, "{point:?}, again");
    }
}

/// The mode of the hosts below, not the size the frame store starts with.
const WIDTH: u32 = 640;
const HEIGHT: u32 = 360;

/// One DisplayLink transfer: the mode, every line filled with its color, a frame sync.
fn frame(color: impl Fn(u32) -> u16) -> Vec<u8> {
    let mut t = Vec::new();
    let mut register = |address: u8, value: u32| t.extend([0xaf, 0x20, address, value as u8]);
    register(0xff, 0);
    for (address, value) in [(0x0f, WIDTH >> 8), (0x10, WIDTH), (0x17, HEIGHT >> 8), (0x18, HEIGHT)] {
        register(address, value);
    }
    // The plane at 0, lines as long as the mode.
    for address in 0x20..0x26 {
        register(address, 0);
    }
    for y in 0..HEIGHT {
        for x in (0..WIDTH).step_by(128) {
            // Fill16: target, total, then one run.
            let target = (y * WIDTH + x) * 2;
            t.extend([0xaf, 0x69, (target >> 16) as u8, (target >> 8) as u8, target as u8, 128, 128]);
            t.extend(color(y).to_be_bytes());
        }
    }
    t.extend([0xaf, 0x20, 0xff, 1]);
    t
}

/// A Windows host that extends its desktop, on the real decoder and publisher, which publishes
/// only when something asks: nobody watches.
fn unwatched_host() -> (Host<Pipeline>, Decoder) {
    let pipeline = Pipeline::new(&usbkvm::parse_options(&["-l", "127.0.0.1:0"]).unwrap());
    let hid = Arc::new(FakeHid::new());
    let usb = Arc::new(FakeUsb::configured());
    usb.set_host_driver(WINDOWS);
    let parts = Parts { screen: pipeline.clone(), video: pipeline.clone(), hid: hid.clone(), usb: usb.clone(), stats: pipeline.clone() };
    let decoder = pipeline.decoder();
    (Host { app: App::new(Config::default(), parts), screen: pipeline, hid, usb }, decoder)
}

#[tokio::test(flavor = "multi_thread")]
async fn an_unwatched_moving_screen_is_not_probed() {
    let (host, mut decoder) = unwatched_host();
    let stop = Arc::new(AtomicBool::new(false));
    let animation = std::thread::spawn({
        let (stop, counters) = (stop.clone(), host.screen.counters.clone());
        move || {
            for i in 0u16.. {
                if stop.load(Ordering::SeqCst) {
                    break;
                }
                decoder.submit(&frame(|y| i ^ y as u16), &counters);
                std::thread::sleep(Duration::from_millis(5));
            }
        }
    });
    let (keyboard, pointer) = run_moving(&host).await;
    stop.store(true, Ordering::SeqCst);
    animation.join().unwrap();
    assert!(keyboard.is_empty() && pointer.is_empty(), "{} keyboard and {} pointer reports", keyboard.len(), pointer.len());
}

#[tokio::test(flavor = "multi_thread")]
async fn an_unwatched_desktop_is_not_taken_for_the_lock_screen() {
    let (host, mut decoder) = unwatched_host();
    decoder.submit(&frame(|_| 0x8410), &host.screen.counters);
    decoder.flush();
    let (keyboard, _) = run(&host, |keyboard, _| win_p_presses(keyboard) == 3).await;
    // Win+P at once (Ctrl first is for a black frame), and more than one try.
    assert_eq!(keyboard[0], [0x08, 0, 0, 0, 0, 0, 0, 0]);
    assert_eq!(win_p_presses(&keyboard), 3);
}

#[tokio::test(flavor = "multi_thread")]
async fn an_unwatched_lock_screen_after_a_watched_desktop_gets_ctrl_and_one_switch() {
    let (host, mut decoder) = unwatched_host();
    decoder.submit(&frame(|_| 0x8410), &host.screen.counters);
    decoder.flush();
    host.app.flush_frame().await;
    assert_eq!(host.screen.size(), (WIDTH, HEIGHT));
    decoder.submit(&frame(|_| 0), &host.screen.counters);
    decoder.flush();
    let (keyboard, _) = run(&host, |keyboard, _| win_p_presses(keyboard) == 1).await;
    assert_eq!(keyboard[0], [0x01, 0, 0, 0, 0, 0, 0, 0]);
    assert_eq!(win_p_presses(&keyboard), 1);
}
