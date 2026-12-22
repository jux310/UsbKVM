//! HTTP API for AI agents: scaled screenshots with sequence
//! numbers, wait for change, batched input.

use std::sync::Arc;
use std::time::Duration;

use axum::body::Body;
use axum::extract::Request;
use axum::response::Response;
use base64::Engine as _;
use http::{HeaderValue, StatusCode, header};

use super::keys;
use super::layout::KeyboardLayout;
use super::screen::{self, AgentRect, AgentRequestError, ImageFormat, ScreenshotOptions};
use crate::api_types::*;
use crate::app::{App, MAX_SCREEN_HEIGHT, MAX_SCREEN_WIDTH};
use crate::hid::{Held, KeyScan, PointerEvent, PointerResult, buttons};
use crate::http::{query_pairs, read_body};

const MAX_REQUEST_BYTES: usize = 256 * 1024;
pub const MAX_ACTIONS: i32 = 100;
pub const MAX_TEXT_LENGTH: i32 = 2000;
pub const MAX_WAIT_MS: i32 = 10_000;
const MAX_TOTAL_WAIT_MS: i32 = 60_000;
const MAX_SETTLE_MS: i32 = 5_000;
pub const MAX_TIMEOUT_MS: i32 = 30_000;
const MAX_HOLD_MS: i32 = 5_000;
const MAX_REPEAT: i32 = 50;
const MAX_SCROLL_AMOUNT: i32 = 50;
const DEFAULT_SETTLE_MS: i32 = 300;
const DEFAULT_TIMEOUT_MS: i32 = 5_000;
const DEFAULT_CHANGE_TIMEOUT_MS: i32 = 1_000;
/// How often a wait looks for a pause from the web UI.
const PAUSE_POLL: Duration = Duration::from_millis(50);
/// Characters of a text action sent together; a pause stops the text between them.
const TEXT_CHUNK: usize = 16;
const DEFAULT_KEY_HOLD_MS: i32 = 30;
const DRAG_STEPS: i32 = 10;

type Fail = AgentRequestError;

fn fail<T>(message: impl Into<String>) -> Result<T, Fail> {
    Err(AgentRequestError(message.into()))
}

/// JSON with `Cache-Control: no-store`.
fn agent_json<T: serde::Serialize>(code: StatusCode, value: &T) -> Response {
    let mut response = crate::http::json(code, value);
    response.headers_mut().insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response
}

fn error(code: StatusCode, error: AgentErrorResponse) -> Response {
    agent_json(code, &error)
}

pub async fn info(app: Arc<App>) -> Response {
    app.flush_frame().await;
    let state = match app.usb.udc_state() {
        Ok(s) => s,
        Err(e) => {
            crate::logger::error(&e.to_string());
            return crate::http::status(StatusCode::INTERNAL_SERVER_ERROR);
        }
    };
    let (width, height) = app.screen.size();
    let leds = app.leds();
    // Not behind a long "Send text" of the web UI, which holds the HID state.
    let held = app.hid.try_held();
    let response = AgentInfoResponse {
        api: "v1".into(),
        screen: AgentScreenInfo { width: width as i32, height: height as i32 },
        seq: app.screen.seq(),
        usb: AgentUsbInfo { state: state.name().into(), attached: state.is_attached() },
        display_enabled: app.usb.display_enabled(),
        absolute_mouse: app.hid.absolute_mouse_active(),
        keyboard_leds: AgentKeyboardLeds { num_lock: leds & 1 != 0, caps_lock: leds & 2 != 0, scroll_lock: leds & 4 != 0 },
        keyboard_layout: app.keyboard_layout.id.clone(),
        instance: app.instance.clone(),
        held: held.as_ref().map(held_names),
        paused: app.agents_state().paused,
        last_change_ms: last_change_ms(&app),
        limits: AgentLimits { max_actions: MAX_ACTIONS, max_text_length: MAX_TEXT_LENGTH, max_wait_ms: MAX_WAIT_MS, max_timeout_ms: MAX_TIMEOUT_MS },
    };
    agent_json(StatusCode::OK, &response)
}

/// Milliseconds since the newest published change, `None` before the first one.
fn last_change_ms(app: &App) -> Option<u64> {
    let seq = app.screen.seq();
    (seq != 0).then(|| app.screen.change_since(seq.wrapping_sub(1), None).last_change.elapsed().as_millis() as u64)
}

pub async fn screenshot(app: Arc<App>, req: Request) -> Response {
    let shot = match parse_screenshot_query(req.uri()) {
        Ok(options) => screen::capture(&app, &options).await,
        Err(e) => Err(e),
    };
    let shot = match shot {
        Ok(s) => s,
        Err(e) => return error(StatusCode::BAD_REQUEST, AgentErrorResponse::new(e.0)),
    };

    let r = shot.region;
    let mut builder = Response::builder()
        .header(header::CONTENT_TYPE, shot.content_type())
        .header(header::CONTENT_LENGTH, shot.data.len())
        .header(header::CACHE_CONTROL, "no-store")
        .header("X-Frame-Seq", shot.seq.to_string())
        .header("X-Scale", round6(shot.scale()).to_string())
        .header("X-Screen-Size", format!("{}x{}", shot.screen_width, shot.screen_height))
        .header("X-Region", format!("{},{},{},{}", r.x, r.y, r.width, r.height))
        .header("X-Image-Size", format!("{}x{}", shot.width, shot.height))
        .header("X-Instance", app.instance.as_str())
        .header("X-Display-Enabled", if app.usb.display_enabled() { "1" } else { "0" });
    if let Some(ms) = last_change_ms(&app) {
        builder = builder.header("X-Last-Change-Ms", ms.to_string());
    }
    builder.body(Body::from(shot.data)).unwrap()
}

pub async fn wait(app: Arc<App>, req: Request) -> Response {
    app.flush_frame().await;
    let mut since = app.screen.seq();
    let mut settle_ms = DEFAULT_SETTLE_MS;
    let mut timeout_ms = DEFAULT_TIMEOUT_MS;
    let mut region = None;
    let parsed = (|| -> Result<(), Fail> {
        for pair in query_pairs(req.uri()) {
            let value = pair.value.as_str();
            match pair.name.as_str() {
                "since" => {
                    since = match value.parse::<u32>() {
                        Ok(v) if !value.is_empty() && value.bytes().all(|b| b.is_ascii_digit()) => v,
                        _ => return fail("since must be a frame sequence number"),
                    }
                }
                "settle_ms" => settle_ms = check_range("settle_ms", parse_int("settle_ms", value)?, 0, MAX_SETTLE_MS)?,
                "timeout_ms" => timeout_ms = check_range("timeout_ms", parse_int("timeout_ms", value)?, 0, MAX_TIMEOUT_MS)?,
                "region" => region = Some(parse_region(value)?),
                name => return fail(format!("unknown parameter \"{name}\"")),
            }
        }
        let (w, h) = app.screen.size();
        if let Some(r) = region
            && (r.x as i64 + r.width as i64 > w as i64 || r.y as i64 + r.height as i64 > h as i64)
        {
            return fail(format!("region is outside the {w}x{h} screen"));
        }
        Ok(())
    })();
    if let Err(e) = parsed {
        return error(StatusCode::BAD_REQUEST, AgentErrorResponse::new(e.0));
    }
    if from_earlier_run(&app, since) {
        return error(
            StatusCode::CONFLICT,
            AgentErrorResponse::new(format!("frame {since} is from before the UsbKVM daemon restarted; take a new screenshot")),
        );
    }

    let (seq, changed, timed_out) = screen::wait_for_settle(app.screen.as_ref(), since, region, settle_ms, timeout_ms, true, 0).await;
    let (w, h) = app.screen.size();
    agent_json(
        StatusCode::OK,
        &AgentWaitResponse {
            seq,
            changed,
            timed_out,
            changed_rects: changed_rects(app.screen.as_ref(), since),
            screen: vec![w as i32, h as i32],
            display_enabled: app.usb.display_enabled(),
        },
    )
}

/// Frame numbers restart with the daemon: one ahead of the current count is from before that.
fn from_earlier_run(app: &App, seq: u32) -> bool {
    (app.screen.seq().wrapping_sub(seq) as i32) < 0
}

#[derive(Clone)]
enum Step {
    Keys(Vec<KeyScan>),
    /// A few characters of a text action: a pause may stop the action between them.
    Text(Vec<KeyScan>),
    Pointer(Vec<PointerEvent>),
    Delay(i32),
}

struct Plan<'a> {
    scale: f64,
    origin_x: i32,
    origin_y: i32,
    screen_width: i32,
    screen_height: i32,
    caps_lock: bool,
    layout: &'a KeyboardLayout,
    steps: Vec<Step>,
    untypeable: Vec<String>,
    total_wait_ms: i64,
    uses_pointer: bool,
}

pub async fn actions(app: Arc<App>, req: Request) -> Response {
    let body = match read_body(req, MAX_REQUEST_BYTES).await {
        Ok(b) => b,
        Err(response) => return response,
    };
    let request: Option<AgentActionsRequest> = match serde_json::from_slice(&body) {
        Ok(r) => r,
        Err(e) => return error(StatusCode::BAD_REQUEST, AgentErrorResponse::new(format!("invalid JSON: {e}"))),
    };

    // The lock is held until the response is built, so the frames and changes a batch reports
    // are its own and the web UI's badge follows one batch at a time. It is taken before
    // planning: Caps Lock and the screen size can change while a batch waits for its turn.
    let lock = app.agent_lock.clone().lock_owned().await;
    // Undo held keys and buttons if the batch fails or the client goes away mid-batch, and
    // tell the web UI when the batch ends.
    let mut guard = ReleaseGuard { app: app.clone(), armed: false, used_pointer: false, lock: Some(lock) };

    // Checked under the lock: a batch queued behind another one must not run once paused.
    if app.agents_state().paused {
        return error(StatusCode::LOCKED, AgentErrorResponse::new("agents are paused from the web UI"));
    }

    // Publish what the host sent before the actions, so it is not taken for their effect.
    app.flush_frame().await;
    let (w, h) = app.screen.size();
    let mut plan = Plan {
        scale: 1.0,
        origin_x: 0,
        origin_y: 0,
        screen_width: w as i32,
        screen_height: h as i32,
        caps_lock: app.leds() & 2 != 0,
        layout: &app.keyboard_layout,
        steps: Vec::new(),
        untypeable: Vec::new(),
        total_wait_ms: 0,
        uses_pointer: false,
    };
    let mut step_action_indexes: Vec<i32> = Vec::new();
    let mut action_index: i32 = -1;
    let mut after = None;
    let mut expect_unchanged = None;

    let planned = (|| -> Result<(), Fail> {
        let Some(request) = &request else {
            return fail("actions is required");
        };
        if request.actions.len() > MAX_ACTIONS as usize {
            return fail(format!("too many actions (maximum {MAX_ACTIONS})"));
        }
        let scale = request.scale.unwrap_or(1.0);
        if !(scale > 0.01 && scale <= 16.0) {
            return fail("scale must be between 0.01 and 16");
        }
        if request.origin.as_ref().is_some_and(|o| o.len() != 2) {
            return fail("origin must be [x, y]");
        }
        plan.scale = scale;
        plan.origin_x = request.origin.as_ref().map_or(0, |o| o[0]);
        plan.origin_y = request.origin.as_ref().map_or(0, |o| o[1]);

        for (i, action) in request.actions.iter().enumerate() {
            action_index = i as i32;
            let Some(action) = action else {
                return fail("action cannot be null");
            };
            plan_action(&mut plan, action)?;
            while step_action_indexes.len() < plan.steps.len() {
                step_action_indexes.push(i as i32);
            }
        }

        action_index = -1;
        if plan.total_wait_ms > MAX_TOTAL_WAIT_MS as i64 {
            return fail(format!("the waits add up to more than {MAX_TOTAL_WAIT_MS} ms"));
        }

        if let Some(e) = &request.expect_unchanged {
            expect_unchanged = Some((e.since, optional_region(e.region.as_deref(), w, h)?, e.instance.clone()));
        }
        if let Some(a) = &request.screenshot_after {
            after = Some(plan_screenshot_after(a, w, h)?);
        }
        Ok(())
    })();

    if let Err(e) = planned {
        let at_action = action_index >= 0;
        return error(
            StatusCode::BAD_REQUEST,
            AgentErrorResponse {
                error: e.0,
                action_index: at_action.then_some(action_index),
                untypeable: (at_action && !plan.untypeable.is_empty()).then(|| plan.untypeable.clone()),
                ..Default::default()
            },
        );
    }
    let request = request.unwrap();

    if plan.uses_pointer && !app.hid.absolute_mouse_active() {
        // Switching the mouse function reconfigures the USB gadget, which this API never does on its own.
        return error(StatusCode::CONFLICT, AgentErrorResponse::new("the absolute mouse is not the active pointer device; select it in the web UI first"));
    }

    if let Some(refused) = check_unchanged(&app, &expect_unchanged, "nothing was sent") {
        return refused;
    }

    let held = app.hid.held().await;
    if !held.is_empty() {
        if request.release_held.unwrap_or(false) {
            // It may hold a Ctrl tap down when the client leaves: the guard releases again.
            guard.armed = true;
            guard.used_pointer = app.hid.absolute_mouse_active();
            let released = release_all(&app, &held).await;
            guard.armed = false;
            guard.used_pointer = false;
            if !released {
                return error(
                    StatusCode::SERVICE_UNAVAILABLE,
                    AgentErrorResponse::new("releasing the held keys and buttons failed (is the USB cable attached to the host?)"),
                );
            }
        } else {
            return error(
                StatusCode::CONFLICT,
                AgentErrorResponse {
                    error: format!("another client holds {}; release them in the web UI or send release_held: true", held_names(&held).join(", ")),
                    held: Some(held_names(&held)),
                    ..Default::default()
                },
            );
        }
        // The release can change the screen (a button release ends a drag) after the host
        // paints, so a check now could pass on the old pixels: the actions were planned on a
        // screen that may no longer be there.
        if expect_unchanged.is_some() {
            return error(
                StatusCode::CONFLICT,
                AgentErrorResponse::new("held keys or buttons were released, which can change the screen; take a new screenshot (only the release was sent)"),
            );
        }
    }

    let seq_before = app.screen.seq();
    guard.armed = true;
    app.update_agents_state(|s| {
        s.active = true;
        s.summary = Some(summarize(&request.actions));
    });
    let mut executed_steps = 0;
    let mut failure = None;
    let mut paused = false;
    while failure.is_none() && executed_steps < plan.steps.len() {
        // A pause from the web UI also stops the batch that is running: between actions (the
        // steps of a modifier click always run together), between the characters of a text and
        // during a wait.
        let step = &plan.steps[executed_steps];
        let new_action = executed_steps == 0 || step_action_indexes[executed_steps] != step_action_indexes[executed_steps - 1];
        if (new_action || matches!(step, Step::Text(_))) && app.agents_state().paused {
            paused = true;
            break;
        }
        match step {
            Step::Keys(scans) | Step::Text(scans) => {
                if !app.hid.send_keyboard(scans, false).await {
                    failure = Some(PointerResult::Failed);
                }
            }
            Step::Pointer(events) => {
                guard.used_pointer = true;
                let result = app.hid.send_absolute_mouse(events, false, false).await;
                if !result.sent() {
                    failure = Some(result);
                }
            }
            Step::Delay(ms) => {
                let end = tokio::time::Instant::now() + Duration::from_millis(*ms as u64);
                while tokio::time::Instant::now() < end {
                    if app.agents_state().paused {
                        paused = true;
                        break;
                    }
                    tokio::time::sleep_until(end.min(tokio::time::Instant::now() + PAUSE_POLL)).await;
                }
                if paused {
                    break;
                }
            }
        }
        if failure.is_none() {
            executed_steps += 1;
        }
    }

    if paused {
        let stopped_at = step_action_indexes[executed_steps];
        let cut_short = executed_steps > 0 && step_action_indexes[executed_steps - 1] == stopped_at;
        guard.release().await;
        let error_text = if cut_short {
            format!("agents were paused from the web UI; the batch stopped during action {stopped_at}, which ran in part")
        } else {
            "agents were paused from the web UI; the batch stopped".to_owned()
        };
        return error(
            StatusCode::LOCKED,
            AgentErrorResponse { error: error_text, action_index: Some(stopped_at), executed: Some(stopped_at), ..Default::default() },
        );
    }
    if let Some(result) = failure {
        let failed_action = step_action_indexes[executed_steps];
        guard.release().await;
        let (code, message) = match result {
            PointerResult::SwitchRefused => (StatusCode::CONFLICT, "the absolute mouse is not the active pointer device; select it in the web UI first"),
            _ => (StatusCode::SERVICE_UNAVAILABLE, "the HID device rejected the input (is the USB cable attached to the host?)"),
        };
        return error(
            code,
            AgentErrorResponse { error: message.into(), action_index: Some(failed_action), executed: Some(failed_action), ..Default::default() },
        );
    }
    guard.armed = false;

    let mut screenshot = None;
    let mut settle = None;
    if let Some(after) = after {
        let (_, changed, timed_out) = screen::wait_for_settle(
            app.screen.as_ref(),
            seq_before,
            after.watch_region,
            after.settle_ms,
            after.timeout_ms,
            after.require_change,
            after.change_timeout_ms,
        )
        .await;
        settle = Some((changed, timed_out));
        if changed || !after.omit_unchanged {
            let mut options = after.options;
            if after.crop_to_changes
                && let Some(mut rects) = app.screen.changed_rects_since(seq_before)
            {
                // Changes outside the watched region (a clock, a caret) do not widen the crop.
                if let Some(watch) = after.watch_region {
                    rects.retain(|r| overlaps(r, watch));
                }
                // The size now: the actions may have switched the screen mode.
                let (w, h) = app.screen.size();
                if let Some(crop) = crop_for_changes(&rects, w as i32, h as i32) {
                    options.region = Some(crop);
                }
            }
            let shot = match screen::capture(&app, &options).await {
                Ok(s) => s,
                Err(e) => {
                    // The actions already ran: the screen size no longer fits the requested region.
                    return error(StatusCode::CONFLICT, AgentErrorResponse { error: e.0, executed: Some(request.actions.len() as i32), ..Default::default() });
                }
            };
            screenshot = Some(AgentScreenshotResult {
                format: if shot.format == ImageFormat::Png { "png" } else { "jpeg" }.into(),
                width: shot.width,
                height: shot.height,
                scale: round6(shot.scale()),
                region: vec![shot.region.x, shot.region.y, shot.region.width, shot.region.height],
                screen: vec![shot.screen_width, shot.screen_height],
                instance: app.instance.clone(),
                seq: shot.seq,
                changed,
                timed_out,
                data: base64::engine::general_purpose::STANDARD.encode(&shot.data),
            });
        }
    }

    agent_json(
        StatusCode::OK,
        &AgentActionsResponse {
            executed: request.actions.len() as i32,
            seq_before,
            seq: app.screen.seq(),
            changed_rects: changed_rects(app.screen.as_ref(), seq_before),
            display_enabled: app.usb.display_enabled(),
            changed: settle.map(|s| s.0),
            timed_out: settle.map(|s| s.1),
            untypeable: (!plan.untypeable.is_empty()).then_some(plan.untypeable),
            screenshot,
        },
    )
}

/// The 409 for `expect_unchanged` when the screen changed after its frame inside its region.
/// A frame from another daemon instance, or ahead of the current count, is from before a
/// restart: unknown, so refused too.
fn check_unchanged(app: &App, expect: &Option<(u32, Option<AgentRect>, Option<String>)>, sent: &str) -> Option<Response> {
    let (since, region, instance) = expect.as_ref()?;
    let other_instance = instance.as_deref().is_some_and(|i| i != app.instance);
    if other_instance || from_earlier_run(app, *since) || app.screen.change_since(*since, region.map(to_rect)).changed {
        return Some(error(StatusCode::CONFLICT, AgentErrorResponse::new(format!("the screen changed after frame {since}; take a new screenshot ({sent})"))));
    }
    None
}

/// What `screenshot_after` asks for, checked.
struct ScreenshotAfter {
    options: ScreenshotOptions,
    watch_region: Option<AgentRect>,
    settle_ms: i32,
    timeout_ms: i32,
    change_timeout_ms: i32,
    require_change: bool,
    crop_to_changes: bool,
    omit_unchanged: bool,
}

fn plan_screenshot_after(after: &AgentScreenshotAfter, w: u32, h: u32) -> Result<ScreenshotAfter, Fail> {
    let settle_ms = check_range("settle_ms", after.settle_ms.unwrap_or(DEFAULT_SETTLE_MS), 0, MAX_SETTLE_MS)?;
    let timeout_ms = check_range("timeout_ms", after.timeout_ms.unwrap_or(DEFAULT_TIMEOUT_MS), 0, MAX_TIMEOUT_MS)?;
    let change_timeout_ms = match after.change_timeout_ms {
        Some(ms) => check_range("change_timeout_ms", ms, 0, MAX_TIMEOUT_MS)?,
        None => DEFAULT_CHANGE_TIMEOUT_MS,
    }
    .min(timeout_ms);
    // Checked against the screen now, so a region that does not fit fails before any input.
    let region = optional_region(after.region.as_deref(), w, h)?;
    let watch_region = match &after.watch_region {
        None => region,
        Some(r) => optional_region(Some(r), w, h)?,
    };
    Ok(ScreenshotAfter {
        options: create_screenshot_options(after.format.as_deref(), after.max_width, after.quality, region)?,
        watch_region,
        settle_ms,
        timeout_ms,
        change_timeout_ms,
        require_change: after.require_change.unwrap_or(false),
        crop_to_changes: after.crop_to_changes.unwrap_or(false),
        omit_unchanged: after.omit_unchanged.unwrap_or(false),
    })
}

/// `[x, y, width, height]` inside the `w` x `h` screen.
fn optional_region(region: Option<&[i32]>, w: u32, h: u32) -> Result<Option<AgentRect>, Fail> {
    let Some(r) = region else {
        return Ok(None);
    };
    if r.len() != 4 {
        return fail("region must be [x, y, width, height]");
    }
    let r = check_region(AgentRect { x: r[0], y: r[1], width: r[2], height: r[3] })?;
    if r.x as i64 + r.width as i64 > w as i64 || r.y as i64 + r.height as i64 > h as i64 {
        return fail(format!("region {},{},{},{} is outside the {w}x{h} screen", r.x, r.y, r.width, r.height));
    }
    Ok(Some(r))
}

fn overlaps(r: &crate::backend::Rect, a: AgentRect) -> bool {
    (r.x as i64) < a.x as i64 + a.width as i64
        && (a.x as i64) < (r.x + r.width) as i64
        && (r.y as i64) < a.y as i64 + a.height as i64
        && (a.y as i64) < (r.y + r.height) as i64
}

fn to_rect(r: AgentRect) -> crate::backend::Rect {
    crate::backend::Rect { x: r.x as u32, y: r.y as u32, width: r.width as u32, height: r.height as u32 }
}

const MAX_CHANGED_RECTS: usize = 8;
/// Padding around the changed area of a cropped screenshot.
const CROP_PADDING: i32 = 32;

/// Up to [`MAX_CHANGED_RECTS`] rectangles covering the changes after `since`, as
/// `[x, y, width, height]`; `None` when the history does not reach back that far.
pub fn changed_rects(screen: &dyn crate::backend::Screen, since: u32) -> Option<Vec<Vec<i32>>> {
    let rects = merge_rects(screen.changed_rects_since(since)?, MAX_CHANGED_RECTS);
    Some(rects.iter().map(|r| vec![r.x as i32, r.y as i32, r.width as i32, r.height as i32]).collect())
}

/// Merges the pair whose bounding box adds the least area until at most `max` are left.
fn merge_rects(mut rects: Vec<crate::backend::Rect>, max: usize) -> Vec<crate::backend::Rect> {
    fn union(a: &crate::backend::Rect, b: &crate::backend::Rect) -> crate::backend::Rect {
        let (x0, y0) = (a.x.min(b.x), a.y.min(b.y));
        let (x1, y1) = ((a.x + a.width).max(b.x + b.width), (a.y + a.height).max(b.y + b.height));
        crate::backend::Rect { x: x0, y: y0, width: x1 - x0, height: y1 - y0 }
    }
    let area = |r: &crate::backend::Rect| r.width as u64 * r.height as u64;
    while rects.len() > max {
        let mut best = (0, 1, u64::MAX);
        for i in 0..rects.len() {
            for j in i + 1..rects.len() {
                let added = area(&union(&rects[i], &rects[j])).saturating_sub(area(&rects[i]) + area(&rects[j]));
                if added < best.2 {
                    best = (i, j, added);
                }
            }
        }
        let merged = union(&rects[best.0], &rects[best.1]);
        rects[best.0] = merged;
        rects.remove(best.1);
    }
    rects
}

/// The padded bounding box of the changes when it covers at most a third of the screen.
fn crop_for_changes(rects: &[crate::backend::Rect], w: i32, h: i32) -> Option<AgentRect> {
    let first = rects.first()?;
    let (mut x0, mut y0, mut x1, mut y1) = (first.x as i32, first.y as i32, (first.x + first.width) as i32, (first.y + first.height) as i32);
    for r in rects {
        x0 = x0.min(r.x as i32);
        y0 = y0.min(r.y as i32);
        x1 = x1.max((r.x + r.width) as i32);
        y1 = y1.max((r.y + r.height) as i32);
    }
    let (x0, y0) = ((x0 - CROP_PADDING).max(0), (y0 - CROP_PADDING).max(0));
    let (x1, y1) = ((x1 + CROP_PADDING).min(w), (y1 + CROP_PADDING).min(h));
    if x1 <= x0 || y1 <= y0 || (x1 - x0) as i64 * (y1 - y0) as i64 * 3 > w as i64 * h as i64 {
        return None;
    }
    Some(AgentRect { x: x0, y: y0, width: x1 - x0, height: y1 - y0 })
}

/// Names of held keys and buttons: `ctrl`, `a`, `left button`.
fn held_names(held: &Held) -> Vec<String> {
    let mut names: Vec<String> = held.keys.iter().map(|u| keys::usage_name(*u)).collect();
    for (bit, name) in [(buttons::LEFT, "left button"), (buttons::MIDDLE, "middle button"), (buttons::RIGHT, "right button")] {
        if held.buttons & bit != 0 {
            names.push(name.to_owned());
        }
    }
    names
}

/// A short description of a batch for the web UI, e.g. "click (812, 340), text (12 characters)".
fn summarize(actions: &[Option<AgentAction>]) -> String {
    let describe = |a: &AgentAction| -> String {
        let point = |x: Option<f64>, y: Option<f64>| match (x, y) {
            (Some(x), Some(y)) => format!(" ({}, {})", x.round(), y.round()),
            _ => String::new(),
        };
        match a.kind.as_str() {
            "key" => format!("key {}", a.keys.as_deref().unwrap_or("")),
            "text" => format!("text ({} characters)", a.text.as_deref().map_or(0, |t| t.chars().count())),
            "wait" => format!("wait {} ms", a.ms.unwrap_or(0)),
            kind => format!("{}{}", kind.replace('_', " "), point(a.x, a.y)),
        }
    };
    let actions: Vec<&AgentAction> = actions.iter().flatten().collect();
    let mut parts: Vec<String> = actions.iter().filter(|a| a.kind != "wait").take(3).map(|a| describe(a)).collect();
    if parts.is_empty() {
        parts = actions.iter().take(3).map(|a| describe(a)).collect();
    }
    let shown = parts.len();
    let mut summary = parts.join(", ");
    let rest = actions.iter().filter(|a| a.kind != "wait").count().saturating_sub(shown);
    if rest > 0 {
        summary.push_str(&format!(" and {rest} more"));
    }
    if summary.is_empty() {
        summary = "screenshot".into();
    }
    summary
}

/// Releasing Alt or Win alone is a tap that opens the menu bar or Start: a Ctrl tap while it
/// is still down turns it into a chord first.
async fn break_alt_tap(app: &App, held: &Held) {
    if held.keys.iter().any(|k| matches!(k, 0xE2 | 0xE3 | 0xE6 | 0xE7)) && !held.keys.contains(&0xE0) {
        app.hid.send_keyboard(&[KeyScan::new(0xE0, true), KeyScan::with_delay(0xE0, false, 30)], false).await;
    }
}

/// Releases every key and button (another client's included); false when a report failed.
async fn release_all(app: &App, held: &Held) -> bool {
    break_alt_tap(app, held).await;
    let keyboard = app.hid.send_keyboard(&[KeyScan::new(keys::LEFT_SHIFT, false)], true).await;
    let release = [PointerEvent::new(buttons::NONE, buttons::ALL, None, 0, 0)];
    let mouse = if app.hid.absolute_mouse_active() {
        app.hid.send_absolute_mouse(&release, true, false).await
    } else {
        app.hid.send_boot_mouse(&release, true, false).await
    };
    keyboard && mouse.sent()
}

/// Cleanup after a failed or aborted batch: release Shift
/// (with a keyboard reset) and, if the pointer was used, every mouse button.
struct ReleaseGuard {
    app: Arc<App>,
    armed: bool,
    used_pointer: bool,
    lock: Option<tokio::sync::OwnedMutexGuard<()>>,
}

async fn release_inputs(app: &App, used_pointer: bool) {
    break_alt_tap(app, &app.hid.held().await).await;
    app.hid.send_keyboard(&[KeyScan::new(keys::LEFT_SHIFT, false)], true).await;
    if used_pointer {
        app.hid.send_absolute_mouse(&[PointerEvent::new(buttons::NONE, buttons::ALL, None, 0, 0)], true, false).await;
    }
}

impl ReleaseGuard {
    async fn release(&mut self) {
        if self.armed {
            release_inputs(&self.app, self.used_pointer).await;
            // Only now: when the client leaves during the release, it is done again.
            self.armed = false;
        }
    }
}

impl Drop for ReleaseGuard {
    fn drop(&mut self) {
        self.app.update_agents_state(|s| s.active = false);
        let lock = self.lock.take();
        if self.armed {
            // Dropped mid-batch (client gone): release in the background, then unlock.
            let app = self.app.clone();
            let used_pointer = self.used_pointer;
            tokio::spawn(async move {
                release_inputs(&app, used_pointer).await;
                drop(lock);
            });
        }
    }
}

fn plan_action(plan: &mut Plan<'_>, action: &AgentAction) -> Result<(), Fail> {
    match action.kind.as_str() {
        "key" => plan_key(plan, action),
        "text" => plan_text(plan, action),
        "move" => {
            let point = require_point(plan, action.x, action.y, "x", "y")?;
            with_modifiers(plan, action, vec![move_to(point)])
        }
        "click" => plan_click(plan, action, parse_button(action.button.as_deref())?, 1),
        "double_click" => plan_click(plan, action, parse_button(action.button.as_deref())?, 2),
        "right_click" => {
            if action.button.is_some() {
                return fail("right_click does not take a button");
            }
            plan_click(plan, action, buttons::RIGHT, 1)
        }
        "drag" => plan_drag(plan, action),
        "scroll" => plan_scroll(plan, action),
        "wait" if action.modifiers.is_some() => fail("modifiers only go with move, click, double_click, right_click, drag and scroll"),
        "wait" => {
            let Some(ms) = action.ms else {
                return fail("wait requires ms");
            };
            let ms = check_range("ms", ms, 0, MAX_WAIT_MS)?;
            plan.total_wait_ms += ms as i64;
            plan.steps.push(Step::Delay(ms));
            Ok(())
        }
        other => fail(format!("unknown action type \"{other}\"")),
    }
}

/// A pointer step, with `modifiers` pressed before it and released after it.
fn with_modifiers(plan: &mut Plan<'_>, action: &AgentAction, events: Vec<PointerEvent>) -> Result<(), Fail> {
    let modifiers = match &action.modifiers {
        None => Vec::new(),
        Some(chord) => {
            let usages = keys::parse_chord(chord).map_err(AgentRequestError)?;
            if !usages.iter().all(|u| keys::is_modifier(*u)) {
                return fail(format!("modifiers must be modifier keys (ctrl, shift, alt, win), not \"{chord}\""));
            }
            usages
        }
    };
    if !modifiers.is_empty() {
        plan.steps.push(Step::Keys(modifiers.iter().map(|u| KeyScan::new(*u, true)).collect()));
    }
    plan.steps.push(Step::Pointer(events));
    if !modifiers.is_empty() {
        plan.steps.push(Step::Keys(modifiers.iter().rev().map(|u| KeyScan::new(*u, false)).collect()));
    }
    plan.uses_pointer = true;
    Ok(())
}

const CAPS_LOCK_USAGE: u8 = 0x39;

fn plan_key(plan: &mut Plan<'_>, action: &AgentAction) -> Result<(), Fail> {
    if action.modifiers.is_some() {
        return fail("modifiers only go with move, click, double_click, right_click, drag and scroll");
    }
    let Some(chord) = &action.keys else {
        return fail("key requires keys");
    };
    let usages = keys::parse_chord(chord).map_err(AgentRequestError)?;
    let repeat = check_range("repeat", action.repeat.unwrap_or(1), 1, MAX_REPEAT)?;
    let hold_ms = check_range("hold_ms", action.hold_ms.unwrap_or(DEFAULT_KEY_HOLD_MS), 0, MAX_HOLD_MS)?;
    plan.total_wait_ms += hold_ms as i64 * repeat as i64;

    // Caps Lock pressed in this batch changes how later text in it is typed.
    if usages.contains(&CAPS_LOCK_USAGE) && repeat % 2 == 1 {
        plan.caps_lock = !plan.caps_lock;
    }
    let down: Vec<KeyScan> = usages.iter().map(|u| KeyScan::new(*u, true)).collect();
    let up: Vec<KeyScan> = usages.iter().rev().map(|u| KeyScan::new(*u, false)).collect();
    for i in 0..repeat {
        plan.steps.push(Step::Keys(down.clone()));
        plan.steps.push(Step::Delay(hold_ms));
        plan.steps.push(Step::Keys(up.clone()));
        if i + 1 < repeat {
            plan.steps.push(Step::Delay(DEFAULT_KEY_HOLD_MS));
        }
    }
    Ok(())
}

fn plan_text(plan: &mut Plan<'_>, action: &AgentAction) -> Result<(), Fail> {
    if action.modifiers.is_some() {
        return fail("modifiers only go with move, click, double_click, right_click, drag and scroll");
    }
    let Some(text) = &action.text else {
        return fail("text requires text");
    };
    if text.chars().count() > MAX_TEXT_LENGTH as usize {
        return fail(format!("text is longer than {MAX_TEXT_LENGTH} characters"));
    }
    let delay = check_range("delay_ms", action.delay_ms.unwrap_or(0), 0, u8::MAX as i32)? as u8;
    let skip_untypeable = action.skip_untypeable.unwrap_or(false);
    let mut chunks: Vec<Vec<KeyScan>> = Vec::new();
    let mut scans = Vec::new();
    let mut in_chunk = 0;
    let mut untypeable: Vec<String> = Vec::new();
    for c in text.chars() {
        if c == '\r' {
            continue;
        }
        let Some(steps) = plan.layout.steps(c, plan.caps_lock) else {
            let value = c.to_string();
            if !untypeable.contains(&value) {
                untypeable.push(value);
            }
            continue;
        };
        // Each step: modifiers down, the key down (after the delay), all up in reverse.
        for chord in steps {
            for &usage in &chord {
                scans.push(if keys::is_modifier(usage) { KeyScan::new(usage, true) } else { KeyScan::with_delay(usage, true, delay) });
            }
            for &usage in chord.iter().rev() {
                scans.push(KeyScan::new(usage, false));
            }
        }
        in_chunk += 1;
        if in_chunk == TEXT_CHUNK {
            chunks.push(std::mem::take(&mut scans));
            in_chunk = 0;
        }
    }
    if !scans.is_empty() {
        chunks.push(scans);
    }

    for value in &untypeable {
        if !plan.untypeable.contains(value) {
            plan.untypeable.push(value.clone());
        }
    }
    if !untypeable.is_empty() && !skip_untypeable {
        return fail(format!("the text has characters that the {} keyboard layout cannot type; nothing was sent", plan.layout.id));
    }
    let presses = chunks.iter().flatten().filter(|s| s.delay > 0).count();
    plan.total_wait_ms += delay as i64 * presses as i64;
    plan.steps.extend(chunks.into_iter().map(Step::Text));
    Ok(())
}

fn plan_click(plan: &mut Plan<'_>, action: &AgentAction, button: u8, count: i32) -> Result<(), Fail> {
    let mut events = Vec::with_capacity(1 + count as usize * 2);
    if action.x.is_some() || action.y.is_some() {
        events.push(move_to(require_point(plan, action.x, action.y, "x", "y")?));
    }
    for i in 0..count {
        events.push(PointerEvent::new(button, buttons::NONE, None, 0, if i == 0 { 30 } else { 80 }));
        events.push(PointerEvent::new(buttons::NONE, button, None, 0, 40));
    }
    with_modifiers(plan, action, events)
}

fn plan_drag(plan: &mut Plan<'_>, action: &AgentAction) -> Result<(), Fail> {
    let button = parse_button(action.button.as_deref())?;
    let from = require_point(plan, action.x, action.y, "x", "y")?;
    let to = require_point(plan, action.to_x, action.to_y, "to_x", "to_y")?;
    let mut events = vec![move_to(from), PointerEvent::new(button, buttons::NONE, None, 0, 50)];
    for i in 1..=DRAG_STEPS {
        let point =
            ((from.0 as i32 + (to.0 as i32 - from.0 as i32) * i / DRAG_STEPS) as i16, (from.1 as i32 + (to.1 as i32 - from.1 as i32) * i / DRAG_STEPS) as i16);
        events.push(PointerEvent::new(buttons::NONE, buttons::NONE, Some(point), 0, if i == 1 { 50 } else { 15 }));
    }
    events.push(PointerEvent::new(buttons::NONE, button, None, 0, 80));
    with_modifiers(plan, action, events)
}

fn plan_scroll(plan: &mut Plan<'_>, action: &AgentAction) -> Result<(), Fail> {
    let wheel: i8 = match action.direction.as_deref() {
        Some("up") => 1,
        Some("down") => -1,
        _ => return fail("scroll requires direction \"up\" or \"down\""),
    };
    let amount = check_range("amount", action.amount.unwrap_or(3), 1, MAX_SCROLL_AMOUNT)?;
    let mut events = Vec::with_capacity(amount as usize + 1);
    if action.x.is_some() || action.y.is_some() {
        events.push(move_to(require_point(plan, action.x, action.y, "x", "y")?));
    }
    for i in 0..amount {
        events.push(PointerEvent::new(buttons::NONE, buttons::NONE, None, wheel, if i == 0 { 30 } else { 15 }));
    }
    with_modifiers(plan, action, events)
}

fn move_to(point: (i16, i16)) -> PointerEvent {
    PointerEvent::new(buttons::NONE, buttons::NONE, Some(point), 0, 0)
}

fn parse_button(button: Option<&str>) -> Result<u8, Fail> {
    match button {
        None | Some("left") => Ok(buttons::LEFT),
        Some("right") => Ok(buttons::RIGHT),
        Some("middle") => Ok(buttons::MIDDLE),
        _ => fail("button must be \"left\", \"right\" or \"middle\""),
    }
}

/// Converts a point in screenshot coordinates to screen pixels.
fn require_point(plan: &Plan<'_>, x: Option<f64>, y: Option<f64>, x_name: &str, y_name: &str) -> Result<(i16, i16), Fail> {
    let (Some(x), Some(y)) = (x, y) else {
        return fail(format!("{x_name} and {y_name} are required"));
    };
    let screen_x = (plan.origin_x as f64 + x / plan.scale).floor();
    let screen_y = (plan.origin_y as f64 + y / plan.scale).floor();
    if !(screen_x >= 0.0 && screen_x < plan.screen_width as f64 && screen_y >= 0.0 && screen_y < plan.screen_height as f64) {
        return fail(format!("point ({x}, {y}) is outside the {}x{} screen at scale {}", plan.screen_width, plan.screen_height, plan.scale));
    }
    Ok((screen_x as i16, screen_y as i16))
}

fn create_screenshot_options(format: Option<&str>, max_width: Option<i32>, quality: Option<i32>, region: Option<AgentRect>) -> Result<ScreenshotOptions, Fail> {
    let format = match format {
        None | Some("jpeg") | Some("jpg") => ImageFormat::Jpeg,
        Some("png") => ImageFormat::Png,
        _ => return fail("format must be \"jpeg\" or \"png\""),
    };
    let max_width = match max_width {
        None => None,
        Some(w) => Some(check_range("max_width", w, screen::MIN_IMAGE_WIDTH, MAX_SCREEN_WIDTH)?),
    };
    Ok(ScreenshotOptions { format, max_width, quality: check_range("quality", quality.unwrap_or(screen::DEFAULT_QUALITY), 1, 100)?, region })
}

fn parse_screenshot_query(uri: &http::Uri) -> Result<ScreenshotOptions, Fail> {
    let mut format = None;
    let mut max_width = None;
    let mut quality = None;
    let mut region = None;
    for pair in query_pairs(uri) {
        match pair.name.as_str() {
            "format" => format = Some(pair.value),
            "max_width" => max_width = Some(parse_int("max_width", &pair.value)?),
            "quality" => quality = Some(parse_int("quality", &pair.value)?),
            "region" => region = Some(parse_region(&pair.value)?),
            name => return fail(format!("unknown parameter \"{name}\"")),
        }
    }
    create_screenshot_options(format.as_deref(), max_width, quality, region)
}

/// An `i32` of ASCII digits with an optional leading sign, nothing else.
fn parse_int(name: &str, value: &str) -> Result<i32, Fail> {
    let digits = value.strip_prefix(['+', '-']).unwrap_or(value);
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return fail(format!("{name} must be an integer"));
    }
    value.parse::<i32>().or_else(|_| fail(format!("{name} must be an integer")))
}

fn check_range(name: &str, value: i32, min: i32, max: i32) -> Result<i32, Fail> {
    if value < min || value > max {
        return fail(format!("{name} must be between {min} and {max}"));
    }
    Ok(value)
}

/// `x,y,width,height`, digits only.
fn parse_region(value: &str) -> Result<AgentRect, Fail> {
    let parts: Vec<&str> = value.split(',').collect();
    let bad = || fail("region must be x,y,width,height");
    if parts.len() != 4 {
        return bad();
    }
    let mut n = [0i32; 4];
    for (i, part) in parts.iter().enumerate() {
        if part.is_empty() || !part.bytes().all(|b| b.is_ascii_digit()) {
            return bad();
        }
        n[i] = match part.parse() {
            Ok(v) => v,
            Err(_) => return bad(),
        };
    }
    check_region(AgentRect { x: n[0], y: n[1], width: n[2], height: n[3] })
}

fn check_region(r: AgentRect) -> Result<AgentRect, Fail> {
    if r.x < 0
        || r.y < 0
        || r.width < 1
        || r.height < 1
        || r.x > MAX_SCREEN_WIDTH
        || r.y > MAX_SCREEN_HEIGHT
        || r.width > MAX_SCREEN_WIDTH
        || r.height > MAX_SCREEN_HEIGHT
    {
        return fail("region is out of range");
    }
    Ok(r)
}

/// Rounds to 6 decimals, midpoints to even.
pub fn round6(value: f64) -> f64 {
    (value * 1e6).round_ties_even() / 1e6
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rounding() {
        assert_eq!(round6(2.0 / 3.0), 0.666667);
        assert_eq!(round6(0.0000005), 0.0);
    }

    static US: std::sync::LazyLock<KeyboardLayout> = std::sync::LazyLock::new(|| KeyboardLayout::load(&crate::assets::Assets::embedded(), "kbdus").unwrap());
    static US_INTL: std::sync::LazyLock<KeyboardLayout> =
        std::sync::LazyLock::new(|| KeyboardLayout::load(&crate::assets::Assets::embedded(), "kbdusx").unwrap());

    fn plan(caps: bool) -> Plan<'static> {
        Plan {
            scale: 1.0,
            origin_x: 0,
            origin_y: 0,
            screen_width: 1920,
            screen_height: 1080,
            caps_lock: caps,
            layout: &US,
            steps: vec![],
            untypeable: vec![],
            total_wait_ms: 0,
            uses_pointer: false,
        }
    }

    fn text(t: &str) -> AgentAction {
        AgentAction { kind: "text".into(), text: Some(t.into()), ..Default::default() }
    }

    fn scans(p: &Plan<'_>) -> Vec<(u8, bool)> {
        p.steps
            .iter()
            .flat_map(|s| match s {
                Step::Keys(k) | Step::Text(k) => k.iter().map(|k| (k.usage, k.down)).collect(),
                _ => vec![],
            })
            .collect()
    }

    #[test]
    fn text_shift_and_caps_lock() {
        let mut p = plan(false);
        plan_text(&mut p, &text("aB!\r\n")).unwrap();
        assert_eq!(
            scans(&p),
            vec![
                (4, true),
                (4, false),
                (0xE1, true),
                (5, true),
                (5, false),
                (0xE1, false),
                (0xE1, true),
                (0x1E, true),
                (0x1E, false),
                (0xE1, false),
                (0x28, true),
                (0x28, false)
            ]
        );
        let mut p = plan(true);
        plan_text(&mut p, &text("aB")).unwrap();
        assert_eq!(scans(&p), vec![(0xE1, true), (4, true), (4, false), (0xE1, false), (5, true), (5, false)]);
        // Caps Lock pressed earlier in the batch counts for the text after it.
        let mut p = plan(false);
        let caps = AgentAction { keys: Some("capslock".into()), ..text("") };
        plan_key(&mut p, &AgentAction { text: None, ..caps }).unwrap();
        p.steps.clear();
        plan_text(&mut p, &text("a")).unwrap();
        assert_eq!(scans(&p), vec![(0xE1, true), (4, true), (4, false), (0xE1, false)]);
        // In a chord too (shift+capslock still toggles it); twice cancels out.
        for (chord, repeat, upper) in [("shift+capslock", 1, true), ("capslock", 2, false), ("shift", 1, false)] {
            let mut p = plan(false);
            plan_key(&mut p, &AgentAction { kind: "key".into(), keys: Some(chord.into()), repeat: Some(repeat), ..Default::default() }).unwrap();
            assert_eq!(p.caps_lock, upper, "{chord} x{repeat}");
        }
    }

    #[test]
    fn untypeable_text() {
        let mut p = plan(false);
        let e = plan_text(&mut p, &text("héé😀")).unwrap_err();
        assert_eq!(e.0, "the text has characters that the kbdus keyboard layout cannot type; nothing was sent");
        assert_eq!(p.untypeable, vec!["é".to_string(), "😀".to_string()]);
        assert!(p.steps.is_empty());

        let mut p = plan(false);
        plan_text(&mut p, &AgentAction { skip_untypeable: Some(true), ..text("hé") }).unwrap();
        assert_eq!(scans(&p), vec![(0x0B, true), (0x0B, false)]);

        let mut p = plan(false);
        let long: String = "😀".repeat(2001);
        assert_eq!(plan_text(&mut p, &text(&long)).unwrap_err().0, "text is longer than 2000 characters");
    }

    #[test]
    fn us_international_text() {
        // The quote is a dead key there: quote then space types it; AltGr+a types á.
        let mut p = Plan { layout: &US_INTL, ..plan(false) };
        plan_text(&mut p, &text("'á")).unwrap();
        assert_eq!(scans(&p), vec![(0x34, true), (0x34, false), (0x2C, true), (0x2C, false), (0xE6, true), (4, true), (4, false), (0xE6, false)]);
    }

    #[test]
    fn pointer_modifiers() {
        let mut p = plan(false);
        plan_click(
            &mut p,
            &AgentAction { kind: "click".into(), x: Some(1.0), y: Some(1.0), modifiers: Some("ctrl+shift".into()), ..Default::default() },
            buttons::LEFT,
            1,
        )
        .unwrap();
        assert_eq!(scans(&p), vec![(0xE0, true), (0xE1, true), (0xE1, false), (0xE0, false)]);
        assert!(matches!(p.steps[1], Step::Pointer(_)));
        let e =
            plan_click(&mut p, &AgentAction { kind: "click".into(), modifiers: Some("ctrl+a".into()), ..Default::default() }, buttons::LEFT, 1).unwrap_err();
        assert_eq!(e.0, "modifiers must be modifier keys (ctrl, shift, alt, win), not \"ctrl+a\"");
    }

    #[test]
    fn rect_merging_and_crop() {
        use crate::backend::Rect;
        let r = |x, y| Rect { x, y, width: 32, height: 32 };
        let rects: Vec<Rect> = (0..10).map(|i| r(i * 100, 0)).collect();
        let merged = merge_rects(rects, 8);
        assert_eq!(merged.len(), 8);
        assert_eq!(merged.iter().map(|r| r.width as u64 * r.height as u64).sum::<u64>(), 8 * 32 * 32 + 2 * 100 * 32);
        assert_eq!(crop_for_changes(&[r(100, 100)], 1600, 900), Some(AgentRect { x: 68, y: 68, width: 96, height: 96 }));
        assert_eq!(crop_for_changes(&[r(0, 0), Rect { x: 0, y: 0, width: 1600, height: 400 }], 1600, 900), None);
        assert_eq!(crop_for_changes(&[], 1600, 900), None);
    }

    #[test]
    fn summaries() {
        let a = |kind: &str| Some(AgentAction { kind: kind.into(), ..Default::default() });
        let click = Some(AgentAction { kind: "click".into(), x: Some(812.4), y: Some(340.0), ..Default::default() });
        assert_eq!(
            summarize(&[click, Some(text("hello")), a("wait"), Some(AgentAction { keys: Some("enter".into()), ..a("key").unwrap() }), a("scroll")]),
            "click (812, 340), text (5 characters), key enter and 1 more"
        );
        assert_eq!(summarize(&[]), "screenshot");
        assert_eq!(summarize(&[a("wait")]), "wait 0 ms");
    }

    #[test]
    fn text_delay_counts_as_wait() {
        let mut p = plan(false);
        plan_text(&mut p, &AgentAction { delay_ms: Some(255), ..text("aB\r\n") }).unwrap();
        assert_eq!(p.total_wait_ms, 3 * 255);
        let mut p = plan(false);
        plan_text(&mut p, &AgentAction { delay_ms: Some(255), ..text(&"a".repeat(2000)) }).unwrap();
        assert!(p.total_wait_ms > MAX_TOTAL_WAIT_MS as i64);
    }

    #[test]
    fn key_plan() {
        let mut p = plan(false);
        plan_key(&mut p, &AgentAction { kind: "key".into(), keys: Some("ctrl+c".into()), repeat: Some(2), ..Default::default() }).unwrap();
        assert_eq!(p.steps.len(), 7);
        assert_eq!(p.total_wait_ms, 60);
        assert_eq!(scans(&p), vec![(0xE0, true), (6, true), (6, false), (0xE0, false), (0xE0, true), (6, true), (6, false), (0xE0, false)]);
        let e = plan_key(&mut p, &AgentAction { kind: "key".into(), keys: Some("ctrl+c".into()), repeat: Some(51), ..Default::default() }).unwrap_err();
        assert_eq!(e.0, "repeat must be between 1 and 50");
    }

    #[test]
    fn points_and_scaling() {
        let mut p = plan(false);
        p.scale = 0.5;
        p.origin_x = 100;
        p.origin_y = 10;
        assert_eq!(require_point(&p, Some(20.9), Some(1.0), "x", "y").unwrap(), (141, 12));
        assert_eq!(require_point(&p, Some(4000.0), Some(1.5), "x", "y").unwrap_err().0, "point (4000, 1.5) is outside the 1920x1080 screen at scale 0.5");
        assert_eq!(require_point(&p, Some(1.0), None, "to_x", "to_y").unwrap_err().0, "to_x and to_y are required");
    }

    #[test]
    fn drag_and_scroll() {
        let mut p = plan(false);
        plan_drag(&mut p, &AgentAction { kind: "drag".into(), x: Some(0.0), y: Some(0.0), to_x: Some(100.0), to_y: Some(50.0), ..Default::default() }).unwrap();
        let Step::Pointer(events) = &p.steps[0] else { panic!() };
        assert_eq!(events.len(), 13);
        assert_eq!(events[2].position, Some((10, 5)));
        assert_eq!(events[11].position, Some((100, 50)));
        assert_eq!(events[12].up, buttons::LEFT);

        plan_scroll(&mut p, &AgentAction { kind: "scroll".into(), direction: Some("down".into()), amount: Some(2), ..Default::default() }).unwrap();
        let Step::Pointer(events) = &p.steps[1] else { panic!() };
        assert_eq!(events.iter().map(|e| (e.wheel, e.delay)).collect::<Vec<_>>(), vec![(-1, 30), (-1, 15)]);
        assert_eq!(
            plan_scroll(&mut p, &AgentAction { kind: "scroll".into(), ..Default::default() }).unwrap_err().0,
            "scroll requires direction \"up\" or \"down\""
        );
    }

    #[test]
    fn query_values() {
        assert_eq!(parse_int("q", "-5").unwrap(), -5);
        assert_eq!(parse_int("q", " 5").unwrap_err().0, "q must be an integer");
        assert_eq!(parse_int("q", "99999999999").unwrap_err().0, "q must be an integer");
        assert_eq!(parse_region("0,0,10,10").unwrap(), AgentRect { x: 0, y: 0, width: 10, height: 10 });
        assert_eq!(parse_region("0,0,10").unwrap_err().0, "region must be x,y,width,height");
        assert_eq!(parse_region("0,0,-1,10").unwrap_err().0, "region must be x,y,width,height");
        assert_eq!(parse_region("0,0,0,10").unwrap_err().0, "region is out of range");
        assert_eq!(parse_region("1921,0,1,1").unwrap_err().0, "region is out of range");
    }
}
