//! What the pages do when streams end, tabs hide or requests fail, in Chrome against the mock.
//! Each check waits for a condition with a deadline, and shortens the page's long waits.

use std::time::{Duration, Instant};

use super::chrome::{Browser, Page};
use super::mock::{H264_PEER, State};

type Check = fn(&Page, &str, &State) -> Result<(), String>;

const CHECKS: [(&str, Check); 11] = [
    ("an outage keeps H.264", outage_keeps_h264),
    ("H.264 returns after a JPEG stream ends", h264_returns_after_jpeg),
    ("a hidden tab streams nothing", hidden_tab),
    ("the wake lock returns with the tab", wake_lock),
    ("a finished stream leaves no listener", no_dead_listeners),
    ("a codec change ends the wait for a retry", codec_change_retries_now),
    ("the JPEG quality stays within 1 to 100", jpeg_quality),
    ("a failed first refresh is made up for", failed_refresh),
    ("networks are scanned when Network opens", scan_on_network),
    ("a refused Wi-Fi password stays on the setup page", setup_refusal_stays),
    ("the lock screen covers the setup page", lock_over_setup),
];

const LIVE: &str = "document.body.dataset.videoState === 'live' && document.body.dataset.usbAttached === '1'";
const LIVE_H264: &str = "document.body.dataset.videoState === 'live' && videoCodecStatus.textContent.startsWith('H.264')";
const LIVE_JPEG: &str = "document.body.dataset.videoState === 'live' && videoCodecStatus.textContent.startsWith('JPEG')";
const SOON: Duration = Duration::from_secs(15);

pub fn check_all(browser: &Browser, origin: &str, state: &State) -> Result<usize, String> {
    let mut failures = 0;
    for (name, check) in CHECKS {
        state.set(true, false, false, false, false, false);
        let page = browser.new_page((1280, 832), false, "light")?;
        let result = check(&page, &format!("{origin}/kvm/viewer.html"), state);
        page.close();
        if let Err(e) = result {
            failures += 1;
            println!("{name}: {e}");
        }
    }
    if failures > 0 { Err(format!("{failures} behavior failures")) } else { Ok(CHECKS.len()) }
}

/// Waits until `done`, about something outside the page.
fn wait(what: &str, done: impl Fn() -> bool) -> Result<(), String> {
    let deadline = Instant::now() + SOON;
    while !done() {
        if Instant::now() > deadline {
            return Err(format!("timed out waiting for {what}"));
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    Ok(())
}

/// Waits for the page to show the [`H264_PEER`]'s stream. A failure says how far WebRTC got,
/// which depends on the machine: its network and Chrome's encoder. The first stream of a new
/// Chrome starts slowly, on a busy machine after more than the 10 s that the page gives it, so
/// there is time for further tries.
fn live_h264(page: &Page) -> Result<(), String> {
    const PEER: &str = "(async () => { const pc = window.h264Peer; if (!pc) return 'no peer'; \
        const stats = [...(await pc.getStats()).values()], sent = stats.find(s => s.type === 'outbound-rtp') ?? {}; \
        return [document.body.dataset.videoState, videoCodecStatus.textContent, pc.connectionState, `ICE ${pc.iceConnectionState}`, \
            `${sent.framesEncoded} frames encoded`, `${sent.framesSent} sent`, \
            ...(pc.localDescription?.sdp.match(/^a=candidate.*$/gm) ?? [])].join(', '); })()";
    page.wait_for(LIVE_H264, 4 * SOON).map_err(|e| format!("{e} ({})", page.evaluate(PEER).map_or_else(|e| e, |peer| peer.to_string())))
}

/// Makes the page's timeouts of the given lengths (ms) take another time.
fn change_timeouts(page: &Page, timeouts: &[(u32, u32)]) -> Result<(), String> {
    page.run_first(&format!(
        "(() => {{ const real = window.setTimeout, lengths = new Map({}); \
         window.setTimeout = (f, ms, ...rest) => real(f, lengths.get(ms) ?? ms, ...rest); }})()",
        serde_json::json!(timeouts)
    ))
}

fn change(id: &str, value: &str) -> String {
    format!("(() => {{ const e = document.getElementById('{id}'); e.value = '{value}'; e.dispatchEvent(new Event('change')); }})()")
}

fn outage_keeps_h264(page: &Page, url: &str, state: &State) -> Result<(), String> {
    state.set_h264(true);
    page.run_first(H264_PEER)?;
    change_timeouts(page, &[(1000, 50), (2000, 50), (4000, 50), (8000, 50)])?;
    page.navigate(url)?;
    live_h264(page)?;
    let before = state.requests("/kvm/screen.webrtc");
    state.set_down(true);
    state.end_streams();
    // Tries that get no answer, one more than Auto takes to give up H.264 for a real failure.
    wait("tries of H.264 during the outage", || state.requests("/kvm/screen.webrtc") >= before + 4)?;
    state.set_down(false);
    live_h264(page)
}

fn h264_returns_after_jpeg(page: &Page, url: &str, state: &State) -> Result<(), String> {
    page.run_first(H264_PEER)?;
    page.navigate(url)?;
    page.wait_for(LIVE_JPEG, SOON)?;
    state.set_h264(true);
    state.end_streams();
    live_h264(page)
}

fn hidden_tab(page: &Page, url: &str, state: &State) -> Result<(), String> {
    state.set_h264(true);
    page.run_first(H264_PEER)?;
    change_timeouts(page, &[(30000, 100)])?;
    page.hide()?;
    page.navigate(url)?;
    page.wait_for("document.body.dataset.usbAttached === '1'", SOON)?;
    if state.requests("/kvm/screen.webrtc") > 0 {
        return Err("a page loaded in a hidden tab asked for the screen".into());
    }
    page.show()?;
    live_h264(page)?;
    page.hide()?;
    wait("the stream to stop in the hidden tab", || state.screen_streams() == 0)?;
    page.show()?;
    live_h264(page)
}

fn wake_lock(page: &Page, url: &str, _state: &State) -> Result<(), String> {
    page.run_first(
        "window.wakeLocks = new Set(); const request = navigator.wakeLock.request.bind(navigator.wakeLock); \
         navigator.wakeLock.request = async kind => { const lock = await request(kind); wakeLocks.add(lock); \
         lock.addEventListener('release', () => wakeLocks.delete(lock)); return lock; }",
    )?;
    page.navigate(url)?;
    page.wait_for(&format!("{LIVE} && wakeLocks.size === 1"), SOON)?;
    page.hide()?;
    page.wait_for("wakeLocks.size === 0", SOON)?;
    page.show()?;
    page.wait_for(&format!("{LIVE} && wakeLocks.size === 1"), SOON)
}

fn no_dead_listeners(page: &Page, url: &str, state: &State) -> Result<(), String> {
    state.set_h264(true);
    page.run_first(H264_PEER)?;
    page.run_first("window.pageErrors = []; addEventListener('error', e => pageErrors.push(e.message))")?;
    page.navigate(url)?;
    live_h264(page)?;
    state.end_streams();
    page.wait_for("document.body.dataset.videoState !== 'live'", SOON)?;
    live_h264(page)?;
    page.evaluate("document.dispatchEvent(new Event('visibilitychange')); if (pageErrors.length) throw Error(pageErrors.join())").map(|_| ())
}

fn codec_change_retries_now(page: &Page, url: &str, state: &State) -> Result<(), String> {
    state.set_video_fails(true);
    // Longer than the check waits.
    change_timeouts(page, &[(1000, 60000)])?;
    page.navigate(url)?;
    page.wait_for("document.body.dataset.video === 'failed'", SOON)?;
    state.set_video_fails(false);
    page.evaluate(&change("videoCodecSelect", "jpeg"))?;
    page.wait_for(LIVE_JPEG, SOON)
}

fn jpeg_quality(page: &Page, url: &str, _state: &State) -> Result<(), String> {
    page.navigate(url)?;
    page.wait_for(LIVE, SOON)?;
    let field = "document.getElementById('jpeg-quality').value";
    for (typed, used) in [("500", "100"), ("50.6", "51"), ("-3", "1")] {
        page.evaluate(&change("jpeg-quality", typed))?;
        page.evaluate(&format!(
            "if ({field} !== '{used}' || JSON.parse(localStorage.settings).jpegQuality !== {used}) \
               throw Error('{typed} became ' + {field} + ', saved ' + localStorage.settings)"
        ))?;
    }
    // One saved out of range (by another version, or in a link).
    page.navigate("about:blank")?;
    page.navigate(&format!("{url}#%7B%22jpegQuality%22:500%7D"))?;
    page.wait_for(&format!("{LIVE} && {field} === '100'"), SOON)
}

fn failed_refresh(page: &Page, url: &str, state: &State) -> Result<(), String> {
    state.fail_first_refresh();
    page.navigate(url)?;
    page.wait_for(LIVE, SOON)
}

fn scan_on_network(page: &Page, url: &str, state: &State) -> Result<(), String> {
    page.navigate(url)?;
    page.wait_for(&format!("{LIVE} && wifiList.children.length > 0"), SOON)?;
    if state.requests("/kvm/wifi/scan") > 0 {
        return Err("loading the page scanned for networks".into());
    }
    let info = state.requests("/kvm/info");
    if info != 2 {
        return Err(format!("loading the page read /kvm/info {info} times instead of twice"));
    }
    page.evaluate("settingsButton.click(); document.querySelector('[aria-controls=settings-network]').click()")?;
    page.wait_for("wifiNearby.children.length > 0", SOON)?;
    page.evaluate("settingsDrawer.close(); settingsButton.click()")?;
    wait("a scan when the drawer opens on Network again", || state.requests("/kvm/wifi/scan") == 2)
}

fn setup_refusal_stays(page: &Page, url: &str, state: &State) -> Result<(), String> {
    state.set(true, false, false, false, true, false);
    change_timeouts(page, &[(2000, 100)])?;
    page.navigate(url)?;
    page.wait_for("document.querySelectorAll('.setup-network').length > 0", SOON)?;
    page.evaluate("document.querySelector('.setup-network').click(); setupPasswordInput.value = 'short'; setupConnectButton.click()")?;
    let refused = "!setupResult.classList.contains('hidden') && setupResult.textContent.includes('8 to 63 characters')";
    page.wait_for(refused, SOON)?;
    let polls = state.requests("/kvm/wifi");
    wait("polls after the refusal", || state.requests("/kvm/wifi") >= polls + 3)?;
    page.evaluate(&format!("if (!({refused})) throw Error('the reason went away: ' + setupResult.className)"))?;
    // Another network starts afresh.
    page.evaluate("setupOtherButton.click(); if (!setupResult.classList.contains('hidden')) throw Error('the reason stayed for another network')").map(|_| ())
}

fn lock_over_setup(page: &Page, url: &str, state: &State) -> Result<(), String> {
    state.set(true, false, false, true, true, false);
    page.navigate(url)?;
    page.wait_for("document.querySelectorAll('.setup-network').length > 0", SOON)?;
    state.log_out();
    page.evaluate("setupScanButton.click()")?;
    page.wait_for("document.body.dataset.locked === '1'", SOON)?;
    page.evaluate(
        "if (!lockForm.contains(document.elementFromPoint(innerWidth / 2, innerHeight / 2)) || document.activeElement !== lockPasswordInput) \
           throw Error('the setup page covers the lock screen')",
    )
    .map(|_| ())
}
