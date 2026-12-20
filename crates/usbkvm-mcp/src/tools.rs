//! The tools: screenshots and the coordinates frames they define, waits, and input.

use std::collections::VecDeque;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use base64::Engine;
use serde_json::{Map, Value, json};

use crate::api::{AGENT, Client, Response};

const INSTRUCTIONS: &str = "\
Controls a remote computer through a UsbKVM device (KVM over IP): you see its
screen as screenshots and send it keyboard and mouse input.

- Take a screenshot before using coordinates. Mouse coordinates are pixels of
  the most recent image this server returned (a screenshot, a zoom or the crop
  an input tool returned); pass screenshot_id to use an earlier one. The server
  converts them to real screen positions.
- Use zoom to read small text: it returns a part of a screenshot at full
  resolution.
- Input tools return what changed once the screen stopped changing
  (screenshot=\"auto\"): a crop around the change, the full screen when much
  changed, or no image when nothing changed. Use screenshot=\"full\" when you
  need the whole screen, \"none\" to skip it.
- Text goes to the window that has focus. Click the field first, in the same
  act batch, before typing into it.
- Text is typed with the host's keyboard layout (info shows it). Characters the
  layout cannot type are reported instead of typed.
- Use act to send several steps in one call (for example click, type, enter).
- If an input call fails in transit, the input may still have reached the
  computer: take a screenshot before retrying.
- wifi_networks, wifi_scan, wifi_add and wifi_remove manage the Wi-Fi networks the UsbKVM
  device itself joins (not the remote computer's). It joins a saved network
  when it is in range and no other one is connected.
";

const INPUT_MAYBE_SENT: &str = "the input may have reached the computer. Take a screenshot before retrying.";
const WIFI_MAYBE_SENT: &str = "the change may have been made. Call wifi_networks before retrying.";

const READ_ONLY_INSTRUCTIONS: &str = "\
Shows a remote computer's screen through a UsbKVM device (KVM over IP), read
only: screenshots, zooms and waits for changes. Use zoom to read small text.
";

const DEFAULT_SETTLE_MS: i64 = 300;
const DEFAULT_TIMEOUT_MS: i64 = 5000;
/// Padding around the change in an auto screenshot after wait_for_change.
const CROP_PADDING: i64 = 32;
/// expect_unchanged watches this far around the points an action uses.
const EXPECT_PADDING: i64 = 64;
/// A zoom is a full-resolution PNG: at most this many screen pixels (the Pi encodes it).
const MAX_ZOOM_PIXELS: i64 = 960 * 600;
const MAX_SHOTS: usize = 32;
/// The daemon's agent API additions are rechecked now and then: it can be rolled back.
const CAPABILITY_TTL: Duration = Duration::from_secs(30);

type ToolResult = Result<Vec<Value>, String>;

/// Geometry of a screenshot handed to the agent.
#[derive(Clone, Debug, PartialEq)]
struct Shot {
    id: String,
    width: f64,
    height: f64,
    /// [x, y, width, height] in screen pixels.
    region: [i64; 4],
    screen: (i64, i64),
    seq: i64,
    /// The daemon instance seq belongs to (frame numbers restart with the daemon).
    instance: Option<String>,
}

fn num(v: f64) -> String {
    if v.fract() == 0.0 { format!("{}", v as i64) } else { format!("{v}") }
}

impl Shot {
    fn full_screen(&self) -> bool {
        self.region == [0, 0, self.screen.0, self.screen.1]
    }

    /// A point of this image in real screen pixels (fractions kept; UsbKVM floors them).
    fn to_screen(&self, x: f64, y: f64, what: &str) -> Result<(f64, f64), String> {
        if !(0.0 <= x && x < self.width && 0.0 <= y && y < self.height) {
            return Err(format!("{what} ({}, {}) is outside screenshot {} ({}x{})", num(x), num(y), self.id, num(self.width), num(self.height)));
        }
        let [rx, ry, rw, rh] = self.region.map(|v| v as f64);
        Ok((rx + x * rw / self.width, ry + y * rh / self.height))
    }

    /// [x, y, width, height] of this image to the screen pixels it covers (cut to the image).
    fn rect_to_screen(&self, rect: &[f64], what: &str) -> Result<[i64; 4], String> {
        let &[x, y, w, h] = rect else {
            return Err(format!("{what} must be [x, y, width, height] in pixels of the screenshot"));
        };
        if w <= 0.0 || h <= 0.0 {
            return Err(format!("{what} needs a positive width and height"));
        }
        self.to_screen(x, y, what)?;
        let [rx, ry, rw, rh] = self.region.map(|v| v as f64);
        let left = (rx + x * rw / self.width).floor() as i64;
        let top = (ry + y * rh / self.height).floor() as i64;
        let right = (rx + (x + w).min(self.width) * rw / self.width).ceil() as i64;
        let bottom = (ry + (y + h).min(self.height) * rh / self.height).ceil() as i64;
        Ok([left, top, (right - left).max(1), (bottom - top).max(1)])
    }

    fn meta(&self) -> Map<String, Value> {
        let mut meta = Map::new();
        meta.insert("screenshot_id".into(), json!(self.id));
        meta.insert("seq".into(), json!(self.seq));
        meta.insert("image_size".into(), json!([self.width as i64, self.height as i64]));
        meta.insert("region".into(), json!(self.region));
        meta.insert("screen".into(), json!([self.screen.0, self.screen.1]));
        if !self.full_screen() {
            meta.insert("note".into(), json!("a part of the screen: coordinates in it are relative to this image"));
        }
        meta
    }
}

#[derive(Default)]
struct Shots {
    shots: VecDeque<Shot>,
    last_full: Option<String>,
    next_id: u64,
}

impl Shots {
    fn remember(&mut self, width: f64, height: f64, region: [i64; 4], screen: (i64, i64), seq: i64, instance: Option<String>) -> Shot {
        self.next_id += 1;
        let shot = Shot { id: format!("s{}", self.next_id), width, height, region, screen, seq, instance };
        self.shots.push_back(shot.clone());
        while self.shots.len() > MAX_SHOTS {
            self.shots.pop_front();
        }
        if shot.full_screen() {
            self.last_full = Some(shot.id.clone());
        }
        shot
    }

    fn get(&self, id: &str) -> Option<&Shot> {
        self.shots.iter().find(|s| s.id == id)
    }

    /// The screenshot coordinates refer to: the named one, or the most recent image.
    fn reference(&self, screenshot_id: Option<&str>) -> Result<Shot, String> {
        match screenshot_id {
            Some(key) => self.get(key).cloned().ok_or_else(|| format!("unknown or expired screenshot_id {key:?}; take a new screenshot")),
            None => self.shots.back().cloned().ok_or_else(|| "take a screenshot first: mouse coordinates refer to a screenshot".into()),
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Mode {
    Auto,
    Full,
    None,
}

/// Tool arguments, with the errors a wrong type gives.
struct Args<'a>(&'a Map<String, Value>);

impl Args<'_> {
    fn get(&self, key: &str) -> Option<&Value> {
        self.0.get(key).filter(|v| !v.is_null())
    }

    fn f64(&self, key: &str) -> Result<Option<f64>, String> {
        self.get(key).map(|v| v.as_f64().ok_or_else(|| format!("{key} must be a number"))).transpose()
    }

    fn req_f64(&self, key: &str) -> Result<f64, String> {
        self.f64(key)?.ok_or_else(|| format!("{key} is required"))
    }

    fn i64(&self, key: &str) -> Result<Option<i64>, String> {
        self.get(key).map(|v| v.as_f64().filter(|f| f.fract() == 0.0).map(|f| f as i64).ok_or_else(|| format!("{key} must be an integer"))).transpose()
    }

    fn bool(&self, key: &str) -> Result<bool, String> {
        self.get(key).map(|v| v.as_bool().ok_or_else(|| format!("{key} must be true or false"))).transpose().map(Option::unwrap_or_default)
    }

    fn str(&self, key: &str) -> Result<Option<&str>, String> {
        self.get(key).map(|v| v.as_str().ok_or_else(|| format!("{key} must be a string"))).transpose()
    }

    fn numbers(&self, key: &str) -> Result<Option<Vec<f64>>, String> {
        self.get(key)
            .map(|v| {
                v.as_array().and_then(|a| a.iter().map(Value::as_f64).collect::<Option<Vec<_>>>()).ok_or_else(|| format!("{key} must be a list of numbers"))
            })
            .transpose()
    }

    fn mode(&self) -> Result<Mode, String> {
        match self.get("screenshot") {
            None => Ok(Mode::Auto),
            Some(Value::Bool(true)) => Ok(Mode::Full),
            Some(Value::Bool(false)) => Ok(Mode::None),
            Some(Value::String(s)) if s == "auto" => Ok(Mode::Auto),
            Some(Value::String(s)) if s == "full" => Ok(Mode::Full),
            Some(Value::String(s)) if s == "none" => Ok(Mode::None),
            _ => Err("screenshot must be \"auto\", \"full\" or \"none\"".into()),
        }
    }
}

/// Options of an action batch.
struct Batch {
    mode: Mode,
    settle_ms: i64,
    timeout_ms: i64,
    require_change: bool,
    watch_region: Option<Vec<f64>>,
    screenshot_id: Option<String>,
    release_held: bool,
    expect_unchanged: bool,
    scale: Option<f64>,
    origin: Option<Vec<f64>>,
}

impl Batch {
    fn new(mode: Mode) -> Self {
        Batch {
            mode,
            settle_ms: DEFAULT_SETTLE_MS,
            timeout_ms: DEFAULT_TIMEOUT_MS,
            require_change: false,
            watch_region: None,
            screenshot_id: None,
            release_held: false,
            expect_unchanged: false,
            scale: None,
            origin: None,
        }
    }

    /// The options every pointer tool shares.
    fn pointer(args: &Args) -> Result<Self, String> {
        let mut batch = Batch::new(args.mode()?);
        batch.screenshot_id = args.str("screenshot_id")?.map(str::to_owned);
        batch.release_held = args.bool("release_held")?;
        Ok(batch)
    }
}

pub struct Server {
    client: Client,
    read_only: bool,
    shots: Mutex<Shots>,
    /// Whether the daemon has this server's agent API additions, and when that was checked.
    current_api: Mutex<Option<(bool, Instant)>>,
}

fn text(value: &Value) -> Vec<Value> {
    vec![json!({"type": "text", "text": value.to_string()})]
}

fn image(data: &[u8], format: &str, meta: &Value) -> Vec<Value> {
    vec![
        json!({
            "type": "image",
            "data": base64::engine::general_purpose::STANDARD.encode(data),
            "mimeType": if format == "png" { "image/png" } else { "image/jpeg" },
        }),
        json!({"type": "text", "text": meta.to_string()}),
    ]
}

fn region_param(region: &[f64]) -> Result<String, String> {
    if region.len() != 4 {
        return Err("region must be [x, y, width, height] in screen pixels".into());
    }
    Ok(region.iter().map(|v| (v.trunc() as i64).to_string()).collect::<Vec<_>>().join(","))
}

fn pair(header: Option<&str>, separator: char) -> Option<(i64, i64)> {
    let (a, b) = header?.split_once(separator)?;
    Some((a.trim().parse().ok()?, b.trim().parse().ok()?))
}

impl Server {
    pub fn new(client: Client, read_only: bool) -> Self {
        Server { client, read_only, shots: Mutex::default(), current_api: Mutex::default() }
    }

    fn shots(&self) -> std::sync::MutexGuard<'_, Shots> {
        self.shots.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn instructions(&self) -> &'static str {
        if self.read_only { READ_ONLY_INSTRUCTIONS } else { INSTRUCTIONS }
    }

    pub fn list(&self) -> Vec<Value> {
        definitions().into_iter().filter(|t| !self.read_only || t.read_only).map(|t| t.json()).collect()
    }

    /// Runs a tool: its content, with `isError` for a failure the agent should read.
    pub fn call(&self, name: &str, arguments: &Value) -> Result<Value, (i64, String)> {
        let known = definitions().into_iter().find(|t| t.name == name && (!self.read_only || t.read_only));
        if known.is_none() {
            return Err((-32602, format!("unknown tool: {name}")));
        }
        let empty = Map::new();
        let args = Args(arguments.as_object().unwrap_or(&empty));
        let result = match name {
            "screenshot" => self.screenshot_tool(&args),
            "zoom" => self.zoom(&args),
            "wait_for_change" => self.wait_for_change(&args),
            "info" => self.client.get(&format!("{AGENT}/info"), &[]).and_then(|r| r.json()).map(|v| text(&v)),
            "act" => self.act_tool(&args),
            "type_text" => self.type_text(&args),
            "key" => self.key(&args),
            "click" => self.click(&args),
            "move" => self.pointer_action(&args, json!({"type": "move"})),
            "drag" => self.drag(&args),
            "scroll" => self.scroll(&args),
            "wifi_networks" => self.client.get("/kvm/wifi", &[]).and_then(|r| r.json()).map(|v| text(&v)),
            "wifi_scan" => self.client.get("/kvm/wifi/scan", &[]).and_then(|r| r.json()).map(|v| text(&v)),
            "wifi_add" => self.wifi_add(&args),
            "wifi_remove" => self.wifi_remove(&args),
            _ => unreachable!(),
        };
        Ok(match result {
            Ok(content) => json!({"content": content, "isError": false}),
            Err(message) => json!({"content": [{"type": "text", "text": message}], "isError": true}),
        })
    }

    fn wifi_add(&self, args: &Args) -> ToolResult {
        let ssid = args.str("ssid")?.ok_or("ssid is required")?;
        let password = args.str("password")?.unwrap_or_default();
        let body = json!({"ssid": ssid, "password": password});
        self.client.post("/kvm/wifi/add", &body, WIFI_MAYBE_SENT)?.json().map(|v| text(&v))
    }

    fn wifi_remove(&self, args: &Args) -> ToolResult {
        let id = args.str("id")?.ok_or("id is required")?;
        self.client.post("/kvm/wifi/remove", &json!({"id": id}), WIFI_MAYBE_SENT)?.json().map(|v| text(&v))
    }

    fn screenshot(&self, max_width: Option<i64>, region: Option<&[f64]>, format: &str, quality: Option<i64>, extra: Option<(&str, Value)>) -> ToolResult {
        let mut query = vec![("format", format.to_owned())];
        if max_width != Some(0) {
            query.push(("max_width", max_width.unwrap_or(self.client.settings.max_width.into()).to_string()));
        }
        if let Some(quality) = quality {
            query.push(("quality", quality.to_string()));
        }
        if let Some(region) = region {
            query.push(("region", region_param(region)?));
        }
        let response = self.client.get(&format!("{AGENT}/screenshot"), &query)?;
        self.screenshot_result(&response, format, extra)
    }

    fn screenshot_result(&self, response: &Response, format: &str, extra: Option<(&str, Value)>) -> ToolResult {
        let bad = |name: &str| format!("UsbKVM sent no valid {name} header");
        let screen = pair(response.header("X-Screen-Size"), 'x').ok_or_else(|| bad("X-Screen-Size"))?;
        let region: Vec<i64> = response.header("X-Region").unwrap_or_default().split(',').filter_map(|v| v.trim().parse().ok()).collect();
        let region: [i64; 4] = region.try_into().map_err(|_| bad("X-Region"))?;
        let (width, height) = match pair(response.header("X-Image-Size"), 'x') {
            Some((w, h)) => (w as f64, h as f64),
            None => {
                // An older daemon: the size from the scale, rounded as it does.
                let scale: f64 = response.header("X-Scale").and_then(|s| s.parse().ok()).ok_or_else(|| bad("X-Scale"))?;
                let width = (region[2] as f64 * scale).round();
                (width, (region[3] as f64 * width / region[2] as f64).round().max(1.0))
            }
        };
        let seq = response.header("X-Frame-Seq").and_then(|s| s.parse().ok()).ok_or_else(|| bad("X-Frame-Seq"))?;
        let shot = self.shots().remember(width, height, region, screen, seq, response.header("X-Instance").map(str::to_owned));
        let mut meta = shot.meta();
        if let Some(ms) = response.header("X-Last-Change-Ms").and_then(|s| s.parse::<i64>().ok()) {
            meta.insert("last_change_ms".into(), json!(ms));
        }
        if response.header("X-Display-Enabled") == Some("0") {
            meta.insert("warning".into(), json!("the host is not using the UsbKVM display: this image may be old"));
        }
        if let Some((key, value)) = extra {
            meta.insert(key.into(), value);
        }
        Ok(image(&response.body, format, &Value::Object(meta)))
    }

    /// Whether the daemon has the newer agent API options (an older one rejects them).
    fn daemon_is_current(&self) -> Result<bool, String> {
        let mut cached = self.current_api.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((current, at)) = *cached
            && at.elapsed() < CAPABILITY_TTL
        {
            return Ok(current);
        }
        let current = self.client.get(&format!("{AGENT}/info"), &[])?.json()?.get("instance").is_some();
        *cached = Some((current, Instant::now()));
        Ok(current)
    }

    fn act(&self, actions: Vec<Value>, batch: Batch) -> ToolResult {
        const POINT_KEYS: [(&str, &str); 2] = [("x", "y"), ("to_x", "to_y")];
        let mut actions: Vec<Map<String, Value>> = actions
            .into_iter()
            .map(|a| match a {
                Value::Object(map) => Ok(map),
                _ => Err("each action must be an object with a \"type\"".to_string()),
            })
            .collect::<Result<_, _>>()?;
        let present = |a: &Map<String, Value>, k: &str| a.get(k).is_some_and(|v| !v.is_null());
        let uses_points = actions.iter().any(|a| POINT_KEYS.iter().any(|(kx, ky)| present(a, kx) || present(a, ky)));
        if batch.origin.is_some() && batch.scale.is_none() {
            return Err("origin goes with scale; with screenshot_id the server knows the origin".into());
        }
        let current = self.daemon_is_current()?;
        if !current && (batch.release_held || batch.expect_unchanged || batch.watch_region.is_some() || actions.iter().any(|a| a.contains_key("modifiers"))) {
            return Err("modifiers, release_held, expect_unchanged and watch_region need a newer UsbKVM daemon".into());
        }
        let mut body = Map::new();
        if let Some(scale) = batch.scale {
            // Legacy: the caller gives the coordinate frame itself.
            body.insert("scale".into(), json!(scale));
            if let Some(origin) = &batch.origin {
                body.insert("origin".into(), json!(origin));
            }
            if batch.watch_region.is_some() || batch.expect_unchanged {
                return Err("watch_region and expect_unchanged need screenshot_id coordinates, not scale".into());
            }
        }
        let mut reference = None;
        let mut points = Vec::new();
        if batch.scale.is_none() && (uses_points || batch.watch_region.is_some() || batch.expect_unchanged) {
            let shot = self.shots().reference(batch.screenshot_id.as_deref())?;
            for action in &mut actions {
                for (kx, ky) in POINT_KEYS {
                    if present(action, kx) || present(action, ky) {
                        let (Some(x), Some(y)) = (action.get(kx).and_then(Value::as_f64), action.get(ky).and_then(Value::as_f64)) else {
                            return Err(format!("{kx} and {ky} go together"));
                        };
                        let (sx, sy) = shot.to_screen(x, y, "point")?;
                        action.insert(kx.into(), json!(sx));
                        action.insert(ky.into(), json!(sy));
                        points.push((sx, sy));
                    }
                }
            }
            reference = Some(shot);
        }
        body.insert("actions".into(), json!(actions));
        if batch.release_held {
            body.insert("release_held".into(), json!(true));
        }
        if batch.expect_unchanged {
            // Only around the points the actions use: a clock or a caret elsewhere is no
            // reason to refuse.
            let shot = reference.as_ref().expect("a reference with expect_unchanged");
            let Some(instance) = &shot.instance else {
                // Taken from an older daemon (or before a restart): its frame number means nothing now.
                return Err(format!("screenshot {} has no daemon instance; take a new screenshot to use expect_unchanged", shot.id));
            };
            let mut expect = json!({"since": shot.seq, "instance": instance});
            if !points.is_empty() {
                let (sw, sh) = shot.screen;
                let x0 = (points.iter().map(|p| p.0).fold(f64::MAX, f64::min) as i64 - EXPECT_PADDING).max(0);
                let y0 = (points.iter().map(|p| p.1).fold(f64::MAX, f64::min) as i64 - EXPECT_PADDING).max(0);
                let x1 = (points.iter().map(|p| p.0).fold(f64::MIN, f64::max) as i64 + EXPECT_PADDING + 1).min(sw);
                let y1 = (points.iter().map(|p| p.1).fold(f64::MIN, f64::max) as i64 + EXPECT_PADDING + 1).min(sh);
                expect["region"] = json!([x0, y0, x1 - x0, y1 - y0]);
            }
            body.insert("expect_unchanged".into(), expect);
        }
        if batch.mode != Mode::None {
            let mut after = json!({
                "settle_ms": batch.settle_ms,
                "timeout_ms": batch.timeout_ms,
                "require_change": batch.require_change,
                "format": "jpeg",
                "max_width": self.client.settings.max_width,
            });
            if let Some(watch) = &batch.watch_region {
                let shot = reference.as_ref().expect("a reference with watch_region");
                after["watch_region"] = json!(shot.rect_to_screen(watch, "watch_region")?);
            }
            if batch.mode == Mode::Auto && current {
                after["crop_to_changes"] = json!(true);
                after["omit_unchanged"] = json!(true);
            }
            body.insert("screenshot_after".into(), after);
        }

        let mut result = match self.client.post(&format!("{AGENT}/actions"), &Value::Object(body), INPUT_MAYBE_SENT)?.json()? {
            Value::Object(result) => result,
            other => return Err(format!("UsbKVM sent an unexpected answer: {other}")),
        };
        let Some(Value::Object(mut shot)) = result.remove("screenshot") else {
            if batch.mode == Mode::Auto && result.get("changed") == Some(&json!(false)) {
                result.insert("note".into(), json!("the screen did not change"));
            }
            return Ok(text(&Value::Object(result)));
        };
        let data = shot.remove("data").and_then(|d| d.as_str().map(str::to_owned)).unwrap_or_default();
        let data = base64::engine::general_purpose::STANDARD.decode(data).map_err(|e| format!("UsbKVM sent an invalid image: {e}"))?;
        let int_list = |v: Option<&Value>| v.and_then(Value::as_array).map(|a| a.iter().filter_map(Value::as_i64).collect::<Vec<_>>()).unwrap_or_default();
        let region: [i64; 4] = int_list(shot.get("region")).try_into().map_err(|_| "UsbKVM sent a screenshot without its region".to_string())?;
        let info = {
            let mut shots = self.shots();
            let screen = match int_list(shot.get("screen")).as_slice() {
                [w, h] => (*w, *h),
                _ => shots.shots.back().map(|s| s.screen).unwrap_or((region[2], region[3])),
            };
            let size = |key: &str| shot.get(key).and_then(Value::as_f64).unwrap_or_default();
            shots.remember(
                size("width"),
                size("height"),
                region,
                screen,
                shot.get("seq").and_then(Value::as_i64).unwrap_or_default(),
                shot.get("instance").and_then(Value::as_str).map(str::to_owned),
            )
        };
        let mut meta = info.meta();
        meta.insert("changed".into(), shot.get("changed").cloned().unwrap_or(Value::Null));
        meta.insert("timed_out".into(), shot.get("timed_out").cloned().unwrap_or(Value::Null));
        result.insert("screenshot".into(), Value::Object(meta));
        let format = shot.get("format").and_then(Value::as_str).unwrap_or("jpeg").to_owned();
        Ok(image(&data, &format, &Value::Object(result)))
    }

    // ---- tools ----

    fn screenshot_tool(&self, args: &Args) -> ToolResult {
        let format = match args.str("format")?.unwrap_or("jpeg") {
            f @ ("jpeg" | "png") => f,
            _ => return Err("format must be jpeg or png".into()),
        };
        self.screenshot(args.i64("max_width")?, args.numbers("region")?.as_deref(), format, args.i64("quality")?, None)
    }

    fn zoom(&self, args: &Args) -> ToolResult {
        let reference = self.shots().reference(args.str("screenshot_id")?)?;
        let rect = [args.req_f64("x")?, args.req_f64("y")?, args.req_f64("width")?, args.req_f64("height")?];
        let region = reference.rect_to_screen(&rect, "the zoom area")?;
        if region[2] * region[3] > MAX_ZOOM_PIXELS {
            return Err(format!(
                "the zoom area is {}x{} screen pixels; zoom into a smaller part (at most about 960x600), or use screenshot for an overview",
                region[2], region[3]
            ));
        }
        self.screenshot(Some(0), Some(&region.map(|v| v as f64)), "png", None, None)
    }

    fn wait_for_change(&self, args: &Args) -> ToolResult {
        let mode = args.mode()?;
        let mut query = vec![
            ("settle_ms", args.i64("settle_ms")?.unwrap_or(DEFAULT_SETTLE_MS).to_string()),
            ("timeout_ms", args.i64("timeout_ms")?.unwrap_or(DEFAULT_TIMEOUT_MS).to_string()),
        ];
        if let Some(since) = args.i64("since")? {
            query.push(("since", since.to_string()));
        }
        let region = args.numbers("region")?;
        if let Some(region) = &region {
            query.push(("region", region_param(region)?));
        }
        let result = self.client.get(&format!("{AGENT}/wait"), &query)?.json()?;
        let changed = result.get("changed").and_then(Value::as_bool).unwrap_or(false);
        if mode == Mode::None || (mode == Mode::Auto && !changed) {
            return Ok(text(&result));
        }
        let mut rects: Vec<[i64; 4]> = result
            .get("changed_rects")
            .and_then(Value::as_array)
            .map(|a| a.iter().filter_map(|r| r.as_array()?.iter().map(Value::as_i64).collect::<Option<Vec<_>>>()?.try_into().ok()).collect())
            .unwrap_or_default();
        if let Some(region) = &region {
            // Only the changes in the watched region (the others did not end the wait).
            let [rx, ry, rw, rh] = [region[0] as i64, region[1] as i64, region[2] as i64, region[3] as i64];
            rects.retain(|r| r[0] < rx + rw && rx < r[0] + r[2] && r[1] < ry + rh && ry < r[1] + r[3]);
        }
        let crop = if mode == Mode::Auto { self.crop(&rects) } else { None };
        let max_width = if crop.is_some() { Some(0) } else { None };
        self.screenshot(max_width, crop.map(|c| c.map(|v| v as f64)).as_ref().map(|c| &c[..]), "jpeg", None, Some(("wait", result)))
    }

    /// The padded box around the changes when it is under a third of the screen.
    fn crop(&self, rects: &[[i64; 4]]) -> Option<[i64; 4]> {
        let shots = self.shots();
        let (sw, sh) = shots.get(shots.last_full.as_deref()?)?.screen;
        if rects.is_empty() {
            return None;
        }
        let x0 = (rects.iter().map(|r| r[0]).min()? - CROP_PADDING).max(0);
        let y0 = (rects.iter().map(|r| r[1]).min()? - CROP_PADDING).max(0);
        let x1 = (rects.iter().map(|r| r[0] + r[2]).max()? + CROP_PADDING).min(sw);
        let y1 = (rects.iter().map(|r| r[1] + r[3]).max()? + CROP_PADDING).min(sh);
        if x1 <= x0 || y1 <= y0 || (x1 - x0) * (y1 - y0) * 3 > sw * sh {
            return None;
        }
        Some([x0, y0, x1 - x0, y1 - y0])
    }

    fn act_tool(&self, args: &Args) -> ToolResult {
        let actions = args.get("actions").and_then(Value::as_array).cloned().ok_or("actions must be a list of action objects")?;
        let mut batch = Batch::new(args.mode()?);
        batch.settle_ms = args.i64("settle_ms")?.unwrap_or(DEFAULT_SETTLE_MS);
        batch.timeout_ms = args.i64("timeout_ms")?.unwrap_or(DEFAULT_TIMEOUT_MS);
        batch.require_change = args.bool("require_change")?;
        batch.watch_region = args.numbers("watch_region")?;
        batch.screenshot_id = args.str("screenshot_id")?.map(str::to_owned);
        batch.release_held = args.bool("release_held")?;
        batch.expect_unchanged = args.bool("expect_unchanged")?;
        batch.scale = args.f64("scale")?;
        batch.origin = args.numbers("origin")?;
        self.act(actions, batch)
    }

    fn type_text(&self, args: &Args) -> ToolResult {
        let text = args.str("text")?.ok_or("text is required")?;
        let mut action = json!({"type": "text", "text": text});
        if args.bool("skip_untypeable")? {
            action["skip_untypeable"] = json!(true);
        }
        if let Some(delay) = args.i64("delay_ms")?.filter(|d| *d != 0) {
            action["delay_ms"] = json!(delay);
        }
        let mut batch = Batch::new(args.mode()?);
        batch.release_held = args.bool("release_held")?;
        self.act(vec![action], batch)
    }

    fn key(&self, args: &Args) -> ToolResult {
        let keys = args.str("keys")?.ok_or("keys is required")?;
        let mut batch = Batch::new(args.mode()?);
        batch.release_held = args.bool("release_held")?;
        self.act(vec![json!({"type": "key", "keys": keys, "repeat": args.i64("repeat")?.unwrap_or(1)})], batch)
    }

    fn button(args: &Args) -> Result<&'static str, String> {
        match args.str("button")?.unwrap_or("left") {
            "left" => Ok("left"),
            "right" => Ok("right"),
            "middle" => Ok("middle"),
            _ => Err("button must be left, right or middle".into()),
        }
    }

    /// A pointer action at (x, y) with the tool's modifiers.
    fn pointer_action(&self, args: &Args, mut action: Value) -> ToolResult {
        action["x"] = json!(args.req_f64("x")?);
        action["y"] = json!(args.req_f64("y")?);
        if let Some(modifiers) = args.str("modifiers")?.filter(|m| !m.is_empty()) {
            action["modifiers"] = json!(modifiers);
        }
        self.act(vec![action], Batch::pointer(args)?)
    }

    fn click(&self, args: &Args) -> ToolResult {
        let kind = if args.bool("double")? { "double_click" } else { "click" };
        self.pointer_action(args, json!({"type": kind, "button": Self::button(args)?}))
    }

    fn drag(&self, args: &Args) -> ToolResult {
        self.pointer_action(args, json!({"type": "drag", "to_x": args.req_f64("to_x")?, "to_y": args.req_f64("to_y")?, "button": Self::button(args)?}))
    }

    fn scroll(&self, args: &Args) -> ToolResult {
        let direction = match args.str("direction")? {
            Some(d @ ("up" | "down")) => d,
            _ => return Err("direction must be up or down".into()),
        };
        self.pointer_action(args, json!({"type": "scroll", "direction": direction, "amount": args.i64("amount")?.unwrap_or(3)}))
    }
}

// ---- tool definitions ----

struct Tool {
    name: &'static str,
    description: &'static str,
    read_only: bool,
    properties: Value,
    required: &'static [&'static str],
}

impl Tool {
    fn json(&self) -> Value {
        json!({
            "name": self.name,
            "description": self.description,
            "inputSchema": {"type": "object", "properties": self.properties, "required": self.required},
            "annotations": if self.read_only {
                json!({"readOnlyHint": true})
            } else {
                json!({"readOnlyHint": false, "destructiveHint": true})
            },
        })
    }
}

fn screenshot_mode() -> Value {
    json!({"anyOf": [{"type": "string", "enum": ["auto", "full", "none"]}, {"type": "boolean"}], "default": "auto"})
}

fn numbers() -> Value {
    json!({"type": "array", "items": {"type": "number"}})
}

fn pointer_properties(extra: Value) -> Value {
    let mut properties = json!({
        "x": {"type": "number", "description": "X in pixels of the screenshot."},
        "y": {"type": "number", "description": "Y in pixels of the screenshot."},
        "screenshot_id": {"type": "string"},
        "screenshot": screenshot_mode(),
        "release_held": {"type": "boolean", "default": false},
    });
    if let (Some(p), Value::Object(extra)) = (properties.as_object_mut(), extra) {
        p.extend(extra);
    }
    properties
}

fn definitions() -> Vec<Tool> {
    vec![
        Tool {
            name: "screenshot",
            description: "Capture the remote screen.\n\nReturns the image and JSON with screenshot_id, seq (frame sequence number, increases when the screen changes), image_size, region and screen size. A full-screen capture becomes the default frame for mouse coordinates.",
            read_only: true,
            properties: json!({
                "max_width": {"type": "integer", "description": "Downscale to at most this width. Default: server setting (1280); 0 for full size."},
                "region": {"type": "array", "items": {"type": "integer"}, "description": "[x, y, width, height] in real screen pixels to capture only a part."},
                "format": {"type": "string", "enum": ["jpeg", "png"], "default": "jpeg", "description": "jpeg (default, smaller) or png (lossless)."},
                "quality": {"type": "integer", "description": "JPEG quality 1-100. Default 80."},
            }),
            required: &[],
        },
        Tool {
            name: "zoom",
            description: "Show a part of a screenshot at full resolution (PNG), to read small text.\n\nThe result has its own screenshot_id: pass it to click inside the zoomed image.",
            read_only: true,
            properties: json!({
                "x": {"type": "number", "description": "Left edge of the part, in pixels of the screenshot."},
                "y": {"type": "number", "description": "Top edge of the part, in pixels of the screenshot."},
                "width": {"type": "number", "description": "Width of the part, in pixels of the screenshot."},
                "height": {"type": "number", "description": "Height of the part, in pixels of the screenshot."},
                "screenshot_id": {"type": "string", "description": "The screenshot the part is given in (default: the most recent image)."},
            }),
            required: &["x", "y", "width", "height"],
        },
        Tool {
            name: "wait_for_change",
            description: "Wait until the remote screen changes and then stays still.\n\nUse it after something slow (an app starting, a page loading) instead of polling screenshots.",
            read_only: true,
            properties: json!({
                "since": {"type": "integer", "description": "Frame seq from an earlier result; returns once the screen changed after it. Default: the current frame, so it waits for the next change."},
                "region": {"type": "array", "items": {"type": "integer"}, "description": "Only watch [x, y, width, height] in real screen pixels."},
                "settle_ms": {"type": "integer", "default": DEFAULT_SETTLE_MS, "description": "How long the screen must stay unchanged (0-5000)."},
                "timeout_ms": {"type": "integer", "default": DEFAULT_TIMEOUT_MS, "description": "Give up after this long (0-30000); timed_out is then true."},
                "screenshot": screenshot_mode(),
            }),
            required: &[],
        },
        Tool {
            name: "info",
            description: "Report the remote screen size, frame seq, USB state, keyboard layout and LEDs, keys held, and whether agents are paused.",
            read_only: true,
            properties: json!({}),
            required: &[],
        },
        Tool {
            name: "act",
            description: "Run a batch of input actions in order, then show what changed.

Each action is an object with a \"type\":
  {\"type\": \"key\", \"keys\": \"ctrl+shift+esc\", \"repeat\": 1, \"hold_ms\": 30}
      Key chord. Names: a-z, 0-9, f1-f12, enter, esc, tab, space, backspace,
      delete, insert, home, end, pageup, pagedown, up, down, left, right,
      ctrl, shift, alt, win, menu, capslock, printscreen, or a raw HID usage
      such as \"0x2c\". Single characters are keys at their US-keyboard positions.
  {\"type\": \"text\", \"text\": \"hello\", \"skip_untypeable\": false, \"delay_ms\": 0}
      Type text with the host's layout. \"\\n\" presses Enter, \"\\t\" presses Tab.
  {\"type\": \"move\", \"x\": 100, \"y\": 200}
  {\"type\": \"click\", \"x\": 100, \"y\": 200, \"button\": \"left\", \"modifiers\": \"ctrl\"}
  {\"type\": \"double_click\", \"x\": 100, \"y\": 200}
  {\"type\": \"right_click\", \"x\": 100, \"y\": 200}
  {\"type\": \"drag\", \"x\": 100, \"y\": 200, \"to_x\": 300, \"to_y\": 200}
  {\"type\": \"scroll\", \"x\": 100, \"y\": 200, \"direction\": \"down\", \"amount\": 3}
  {\"type\": \"wait\", \"ms\": 500}
Pointer actions take \"modifiers\" (e.g. \"ctrl\", \"shift\", \"ctrl+shift\") held during them.

Coordinates are pixels of the screenshot screenshot_id (default: the most recent image). The whole batch is validated first: if any action is invalid nothing is sent.",
            read_only: false,
            properties: json!({
                "actions": {"type": "array", "items": {"type": "object"}, "description": "Up to 100 actions."},
                "screenshot": screenshot_mode(),
                "settle_ms": {"type": "integer", "default": DEFAULT_SETTLE_MS, "description": "How long the screen must stay unchanged before the screenshot."},
                "timeout_ms": {"type": "integer", "default": DEFAULT_TIMEOUT_MS, "description": "Maximum time to wait for the screen to settle."},
                "require_change": {"type": "boolean", "default": false, "description": "Wait (up to timeout_ms) for the screen to change; otherwise an unchanged screen counts as settled after about a second."},
                "watch_region": {"type": "array", "items": {"type": "number"}, "description": "Only wait for changes in [x, y, width, height] (screenshot pixels), e.g. to ignore a clock or a blinking cursor elsewhere."},
                "screenshot_id": {"type": "string", "description": "The screenshot the coordinates refer to."},
                "release_held": {"type": "boolean", "default": false, "description": "Release keys or buttons another client (the web UI) left held, instead of refusing to run. With expect_unchanged, a release stops the batch: take a new screenshot, since the release may have changed the screen."},
                "expect_unchanged": {"type": "boolean", "default": false, "description": "Refuse to run (nothing sent) if the screen changed since that screenshot, so a click does not land on something that moved."},
                "scale": {"type": "number", "description": "Legacy: screenshot pixels per screen pixel, instead of screenshot_id."},
                "origin": numbers(),
            }),
            required: &["actions"],
        },
        Tool {
            name: "type_text",
            description: "Type text into the focused window, with the host's keyboard layout. \"\\n\" presses Enter.\n\nIf the text has characters the layout cannot type (emoji, for example), nothing is typed and the error lists them, unless skip_untypeable is true.",
            read_only: false,
            properties: json!({
                "text": {"type": "string"},
                "screenshot": screenshot_mode(),
                "skip_untypeable": {"type": "boolean", "default": false},
                "delay_ms": {"type": "integer", "default": 0, "description": "Pause before each key press (0-255), for apps that drop fast input."},
                "release_held": {"type": "boolean", "default": false},
            }),
            required: &["text"],
        },
        Tool {
            name: "key",
            description: "Press a key or chord, for example \"enter\", \"ctrl+c\", \"alt+tab\", \"win+r\", \"ctrl+shift+esc\".",
            read_only: false,
            properties: json!({
                "keys": {"type": "string", "description": "Key names joined with \"+\". See act for the list of names."},
                "repeat": {"type": "integer", "default": 1, "description": "Number of presses (1-50)."},
                "screenshot": screenshot_mode(),
                "release_held": {"type": "boolean", "default": false},
            }),
            required: &["keys"],
        },
        Tool {
            name: "click",
            description: "Click at a point of a screenshot (default: the most recent image).",
            read_only: false,
            properties: pointer_properties(json!({
                "button": {"type": "string", "enum": ["left", "right", "middle"], "default": "left"},
                "double": {"type": "boolean", "default": false, "description": "Double click."},
                "modifiers": {"type": "string", "description": "Keys held during the click, e.g. \"ctrl\" or \"shift\"."},
            })),
            required: &["x", "y"],
        },
        Tool {
            name: "move",
            description: "Move the pointer to a point of a screenshot, to hover (tooltips, menus).",
            read_only: false,
            properties: pointer_properties(json!({})),
            required: &["x", "y"],
        },
        Tool {
            name: "drag",
            description: "Press at (x, y), move to (to_x, to_y) and release: select text, move or resize windows.",
            read_only: false,
            properties: pointer_properties(json!({
                "to_x": {"type": "number"},
                "to_y": {"type": "number"},
                "button": {"type": "string", "enum": ["left", "right", "middle"], "default": "left"},
                "modifiers": {"type": "string"},
            })),
            required: &["x", "y", "to_x", "to_y"],
        },
        Tool {
            name: "scroll",
            description: "Move the pointer to a point of a screenshot and turn the mouse wheel.",
            read_only: false,
            properties: pointer_properties(json!({
                "direction": {"type": "string", "enum": ["up", "down"], "description": "up or down."},
                "amount": {"type": "integer", "default": 3, "description": "Wheel notches (1-50)."},
                "modifiers": {"type": "string", "description": "Keys held while scrolling, e.g. \"ctrl\" to zoom."},
            })),
            required: &["x", "y", "direction"],
        },
        Tool {
            name: "wifi_networks",
            description: "List the Wi-Fi networks saved on the UsbKVM device (not on the remote computer): id, ssid and whether the device is connected through it.",
            read_only: true,
            properties: json!({}),
            required: &[],
        },
        Tool {
            name: "wifi_scan",
            description: "Scan for the Wi-Fi networks in range of the UsbKVM device (not of the remote computer): ssid, signal (0-100), whether it needs a password and whether it is saved, strongest first. Takes a few seconds.",
            read_only: true,
            properties: json!({}),
            required: &[],
        },
        Tool {
            name: "wifi_add",
            description: "Save a Wi-Fi network on the UsbKVM device. It joins it when it is in range and no other saved network is connected (the Raspberry Pi Zero 2 W only sees 2.4 GHz). Returns the saved networks.\n\nA network that is saved already is refused: remove it first to change its password.",
            read_only: false,
            properties: json!({
                "ssid": {"type": "string", "description": "Network name, exactly as broadcast (1-32 bytes)."},
                "password": {"type": "string", "description": "WPA password (8-63 characters, or 64 hex digits). Omit or leave empty for an open network."},
            }),
            required: &["ssid"],
        },
        Tool {
            name: "wifi_remove",
            description: "Remove a saved Wi-Fi network from the UsbKVM device by its id (from wifi_networks). Removing the network in use cuts the device's link (and this server's): it then joins another saved network or starts its setup network. Returns the saved networks.",
            read_only: false,
            properties: json!({
                "id": {"type": "string", "description": "The network's id from wifi_networks."},
            }),
            required: &["id"],
        },
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    fn shot(width: f64, height: f64, region: [i64; 4]) -> Shot {
        Shot { id: "s1".into(), width, height, region, screen: (1920, 1080), seq: 7, instance: Some("i".into()) }
    }

    #[test]
    fn points_scale_to_the_screen_and_stay_inside_the_image() {
        let full = shot(1280.0, 720.0, [0, 0, 1920, 1080]);
        assert_eq!(full.to_screen(640.0, 360.0, "point").unwrap(), (960.0, 540.0));
        assert!(full.to_screen(1280.0, 0.0, "point").is_err());
        let part = shot(400.0, 200.0, [100, 50, 400, 200]);
        assert_eq!(part.to_screen(10.0, 20.0, "point").unwrap(), (110.0, 70.0));
        assert!(!part.full_screen());
    }

    #[test]
    fn rects_cover_whole_screen_pixels() {
        let full = shot(1280.0, 720.0, [0, 0, 1920, 1080]);
        assert_eq!(full.rect_to_screen(&[10.0, 10.0, 100.0, 50.0], "r").unwrap(), [15, 15, 150, 75]);
        // Cut to the image.
        assert_eq!(full.rect_to_screen(&[1200.0, 700.0, 500.0, 500.0], "r").unwrap(), [1800, 1050, 120, 30]);
        assert!(full.rect_to_screen(&[0.0, 0.0, 0.0, 5.0], "r").is_err());
        assert!(full.rect_to_screen(&[0.0, 0.0, 5.0], "r").is_err());
    }

    #[test]
    fn the_last_image_is_the_reference_and_old_ones_expire() {
        let mut shots = Shots::default();
        let first = shots.remember(1280.0, 720.0, [0, 0, 1920, 1080], (1920, 1080), 1, None);
        let crop = shots.remember(100.0, 100.0, [10, 10, 100, 100], (1920, 1080), 2, None);
        assert_eq!(shots.reference(None).unwrap(), crop);
        assert_eq!(shots.reference(Some(&first.id)).unwrap(), first);
        assert_eq!(shots.last_full.as_deref(), Some(first.id.as_str()));
        for _ in 0..MAX_SHOTS {
            shots.remember(1.0, 1.0, [0, 0, 1, 1], (1920, 1080), 3, None);
        }
        assert!(shots.reference(Some(&first.id)).is_err());
    }

    #[test]
    fn every_tool_has_a_schema_and_read_only_ones_are_marked() {
        let tools = definitions();
        assert_eq!(tools.len(), 15);
        assert_eq!(
            tools.iter().filter(|t| t.read_only).map(|t| t.name).collect::<Vec<_>>(),
            ["screenshot", "zoom", "wait_for_change", "info", "wifi_networks", "wifi_scan"]
        );
        for tool in &tools {
            let json = tool.json();
            for required in tool.required {
                assert!(json["inputSchema"]["properties"].get(*required).is_some(), "{} {}", tool.name, required);
            }
        }
    }
}
