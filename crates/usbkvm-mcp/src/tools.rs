//! The tools: screenshots and the coordinates frames they define, waits, and input.

use std::collections::VecDeque;
use std::sync::Mutex;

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
/// A zoom is a full-resolution PNG: at most this many screen pixels (the Pi encodes it), and
/// this many on a side: a model may shrink a longer image, and then its coordinates are off.
const MAX_ZOOM_PIXELS: i64 = 960 * 600;
const MAX_ZOOM_SIDE: i64 = 1280;
const MAX_SHOTS: usize = 32;
const DISPLAY_OFF: &str = "the host is not using the UsbKVM display: what it shows may be old, and input can work without changing it";

/// What a tool returns: MCP content, and the id of the image in it.
struct Content {
    items: Vec<Value>,
    shot: Option<String>,
}

type ToolResult = Result<Content, String>;

/// The result of a tool call, to send to the client and then pass to [`Server::seen`].
pub struct Answer {
    pub result: Value,
    shot: Option<String>,
}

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
    instance: String,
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
            meta.insert(
                "note".into(),
                json!("a part of the screen, and now the default frame for coordinates: pass screenshot_id to use those of an earlier image"),
            );
        }
        meta
    }
}

#[derive(Default)]
struct Shots {
    shots: VecDeque<Shot>,
    /// The image the agent received last.
    latest: Option<String>,
    next_id: u64,
}

impl Shots {
    fn remember(&mut self, width: f64, height: f64, region: [i64; 4], screen: (i64, i64), seq: i64, instance: String) -> Shot {
        self.next_id += 1;
        let shot = Shot { id: format!("s{}", self.next_id), width, height, region, screen, seq, instance };
        self.shots.push_back(shot.clone());
        while self.shots.len() > MAX_SHOTS {
            self.shots.pop_front();
        }
        shot
    }

    /// The screenshot coordinates refer to: the named one ([`Server::name_frame`] names the
    /// most recent image when the agent did not).
    fn reference(&self, screenshot_id: Option<&str>) -> Result<Shot, String> {
        let id = screenshot_id.ok_or("take a screenshot first: mouse coordinates refer to a screenshot")?;
        self.shots.iter().find(|s| s.id == id).cloned().ok_or_else(|| format!("unknown or expired screenshot_id {id:?}; take a new screenshot"))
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
}

fn text(value: &Value) -> Content {
    Content { items: vec![json!({"type": "text", "text": value.to_string()})], shot: None }
}

fn image(data: &[u8], format: &str, shot: Shot, meta: &Value) -> Content {
    let items = vec![
        json!({
            "type": "image",
            "data": base64::engine::general_purpose::STANDARD.encode(data),
            "mimeType": if format == "png" { "image/png" } else { "image/jpeg" },
        }),
        json!({"type": "text", "text": meta.to_string()}),
    ];
    Content { items, shot: Some(shot.id) }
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

/// Whether the host's display is off, from the `display_enabled` of an answer, which only
/// stays in it as a warning.
fn display_off(result: &mut Map<String, Value>) -> bool {
    let off = result.remove("display_enabled") == Some(Value::Bool(false));
    if off {
        result.insert("warning".into(), json!(DISPLAY_OFF));
    }
    off
}

/// The padded box around the changes when it is at most a third of the screen.
fn crop(rects: &[[i64; 4]], (sw, sh): (i64, i64)) -> Option<[i64; 4]> {
    let x0 = (rects.iter().map(|r| r[0]).min()? - CROP_PADDING).max(0);
    let y0 = (rects.iter().map(|r| r[1]).min()? - CROP_PADDING).max(0);
    let x1 = (rects.iter().map(|r| r[0] + r[2]).max()? + CROP_PADDING).min(sw);
    let y1 = (rects.iter().map(|r| r[1] + r[3]).max()? + CROP_PADDING).min(sh);
    if x1 <= x0 || y1 <= y0 || (x1 - x0) * (y1 - y0) * 3 > sw * sh {
        return None;
    }
    Some([x0, y0, x1 - x0, y1 - y0])
}

impl Server {
    pub fn new(client: Client, read_only: bool) -> Self {
        Server { client, read_only, shots: Mutex::default() }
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

    fn tool(&self, name: &str) -> Option<Tool> {
        definitions().into_iter().find(|t| t.name == name && (!self.read_only || t.read_only))
    }

    /// Whether the tool changes something, so its calls run in order.
    pub fn is_input(&self, name: &str) -> bool {
        self.tool(name).is_some_and(|t| !t.read_only)
    }

    /// Fills in the `screenshot_id` a call left out: the image the agent received last. To be
    /// done when the call arrives: by the time it runs, another call sent with it can have
    /// returned an image that its coordinates do not come from.
    pub fn name_frame(&self, name: &str, arguments: &mut Value) {
        if let Value::Object(arguments) = arguments
            && arguments.get("screenshot_id").is_none_or(Value::is_null)
            && self.tool(name).is_some_and(|t| t.properties.get("screenshot_id").is_some())
            && let Some(latest) = &self.shots().latest
        {
            arguments.insert("screenshot_id".into(), json!(latest));
        }
    }

    /// The agent receives this answer: its image is now the default frame. One that is never
    /// sent (a cancelled call) is not.
    pub fn seen(&self, answer: &Answer) {
        if let Some(shot) = &answer.shot {
            self.shots().latest = Some(shot.clone());
        }
    }

    /// See [`Client::start_input`].
    pub fn start_input(&self) {
        self.client.start_input();
    }

    /// See [`Client::stop_input`]. A change to the Wi-Fi networks is not stopped halfway.
    pub fn stop_input(&self) {
        self.client.stop_input();
    }

    /// Runs a tool: its content, with `isError` for a failure the agent should read.
    pub fn call(&self, name: &str, arguments: &Value) -> Result<Answer, (i64, String)> {
        let Some(tool) = self.tool(name) else {
            return Err((-32602, format!("unknown tool: {name}")));
        };
        Ok(match self.run(&tool, arguments) {
            Ok(content) => Answer { result: json!({"content": content.items, "isError": false}), shot: content.shot },
            Err(message) => Answer { result: json!({"content": [{"type": "text", "text": message}], "isError": true}), shot: None },
        })
    }

    fn run(&self, tool: &Tool, arguments: &Value) -> ToolResult {
        let empty = Map::new();
        let args = match arguments {
            Value::Object(arguments) => arguments,
            Value::Null => &empty,
            _ => return Err("the arguments must be an object".into()),
        };
        tool.check_names(args)?;
        let args = Args(args);
        match tool.name {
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
        }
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
        let (width, height) = pair(response.header("X-Image-Size"), 'x').ok_or_else(|| bad("X-Image-Size"))?;
        let seq = response.header("X-Frame-Seq").and_then(|s| s.parse().ok()).ok_or_else(|| bad("X-Frame-Seq"))?;
        let instance = response.header("X-Instance").ok_or_else(|| bad("X-Instance"))?.to_owned();
        let shot = self.shots().remember(width as f64, height as f64, region, screen, seq, instance);
        let mut meta = shot.meta();
        if let Some(ms) = response.header("X-Last-Change-Ms").and_then(|s| s.parse::<i64>().ok()) {
            meta.insert("last_change_ms".into(), json!(ms));
        }
        if response.header("X-Display-Enabled") == Some("0") {
            meta.insert("warning".into(), json!(DISPLAY_OFF));
        }
        if let Some((key, value)) = extra {
            meta.insert(key.into(), value);
        }
        Ok(image(&response.body, format, shot, &Value::Object(meta)))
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
        let mut body = Map::new();
        let mut reference = None;
        let mut points = Vec::new();
        if uses_points || batch.watch_region.is_some() || batch.expect_unchanged {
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
            let mut expect = json!({"since": shot.seq, "instance": shot.instance});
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
            if batch.mode == Mode::Auto {
                after["crop_to_changes"] = json!(true);
                after["omit_unchanged"] = json!(true);
            }
            body.insert("screenshot_after".into(), after);
        }

        let mut result = match self.client.post_input(&Value::Object(body))?.json()? {
            Value::Object(result) => result,
            other => return Err(format!("UsbKVM sent an unexpected answer: {other}")),
        };
        let display_off = display_off(&mut result);
        let Some(Value::Object(mut shot)) = result.remove("screenshot") else {
            if !display_off && batch.mode == Mode::Auto && result.get("changed") == Some(&json!(false)) {
                result.insert("note".into(), json!("the screen did not change"));
            }
            return Ok(text(&Value::Object(result)));
        };
        let data = shot.remove("data").and_then(|d| d.as_str().map(str::to_owned)).unwrap_or_default();
        let data = base64::engine::general_purpose::STANDARD.decode(data).map_err(|e| format!("UsbKVM sent an invalid image: {e}"))?;
        let int_list = |v: Option<&Value>| v.and_then(Value::as_array).map(|a| a.iter().filter_map(Value::as_i64).collect::<Vec<_>>()).unwrap_or_default();
        let region: [i64; 4] = int_list(shot.get("region")).try_into().map_err(|_| "UsbKVM sent a screenshot without its region".to_string())?;
        let [w, h]: [i64; 2] = int_list(shot.get("screen")).try_into().map_err(|_| "UsbKVM sent a screenshot without the screen size".to_string())?;
        let size = |key: &str| shot.get(key).and_then(Value::as_f64).unwrap_or_default();
        let seq = shot.get("seq").and_then(Value::as_i64).unwrap_or_default();
        let instance = shot.get("instance").and_then(Value::as_str).unwrap_or_default().to_owned();
        let info = self.shots().remember(size("width"), size("height"), region, (w, h), seq, instance);
        let mut meta = info.meta();
        meta.insert("changed".into(), shot.get("changed").cloned().unwrap_or(Value::Null));
        meta.insert("timed_out".into(), shot.get("timed_out").cloned().unwrap_or(Value::Null));
        result.insert("screenshot".into(), Value::Object(meta));
        let format = shot.get("format").and_then(Value::as_str).unwrap_or("jpeg").to_owned();
        Ok(image(&data, &format, info, &Value::Object(result)))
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
        if region[2] * region[3] > MAX_ZOOM_PIXELS || region[2].max(region[3]) > MAX_ZOOM_SIDE {
            return Err(format!(
                "the zoom area is {}x{} screen pixels; zoom into a smaller part (at most about 960x600, and {MAX_ZOOM_SIDE} on a side), or use screenshot for an overview",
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
        let Value::Object(mut result) = self.client.get(&format!("{AGENT}/wait"), &query)?.json()? else {
            return Err("UsbKVM sent an unexpected answer to a wait".into());
        };
        display_off(&mut result);
        let screen = result.remove("screen").and_then(|s| Some((s.get(0)?.as_i64()?, s.get(1)?.as_i64()?)));
        let changed = result.get("changed").and_then(Value::as_bool).unwrap_or(false);
        if mode == Mode::None || (mode == Mode::Auto && !changed) {
            return Ok(text(&Value::Object(result)));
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
        let crop = if mode == Mode::Auto { screen.and_then(|screen| crop(&rects, screen)) } else { None };
        self.screenshot(None, crop.map(|c| c.map(|v| v as f64)).as_ref().map(|c| &c[..]), "jpeg", None, Some(("wait", Value::Object(result))))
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
    /// Refuses a misnamed argument: ignoring it would do something else than was asked.
    fn check_names(&self, arguments: &Map<String, Value>) -> Result<(), String> {
        let known = self.properties.as_object().map(|p| p.keys().map(String::as_str).collect::<Vec<_>>()).unwrap_or_default();
        match arguments.keys().find(|name| !known.contains(&name.as_str())) {
            Some(name) if known.is_empty() => Err(format!("{} takes no arguments, not {name:?}", self.name)),
            Some(name) => Err(format!("{} has no argument {name:?} (it takes {})", self.name, known.join(", "))),
            None => Ok(()),
        }
    }

    fn json(&self) -> Value {
        json!({
            "name": self.name,
            "description": self.description,
            "inputSchema": {"type": "object", "properties": self.properties, "required": self.required, "additionalProperties": false},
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
            description: "Capture the remote screen.\n\nReturns the image and JSON with screenshot_id, seq (frame sequence number, increases when the screen changes), image_size, region and screen size. Every image this server returns (this one, a zoom, the crop of an input tool) becomes the default frame for mouse coordinates.",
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
            description: "Show a part of a screenshot at full resolution (PNG), to read small text.\n\nThe result becomes the default frame for mouse coordinates, to click inside the zoomed image; to use coordinates of an earlier image, pass its screenshot_id.",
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
            properties: pointer_properties(json!({
                "modifiers": {"type": "string", "description": "Keys held during the move, e.g. \"ctrl\" or \"shift\"."},
            })),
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
    use crate::fake::{FakeDaemon, Reply, Seen, executed};

    fn shot(width: f64, height: f64, region: [i64; 4]) -> Shot {
        Shot { id: "s1".into(), width, height, region, screen: (1920, 1080), seq: 7, instance: "i".into() }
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
    fn the_last_image_seen_is_the_default_frame_and_old_ones_expire() {
        let daemon = FakeDaemon::start(|_, _| None);
        let server = daemon.server();
        let remember = |region| server.shots().remember(100.0, 100.0, region, (1920, 1080), 1, "i".into()).id;
        let seen = |id: &str| server.seen(&Answer { result: Value::Null, shot: Some(id.to_owned()) });
        let frame = |arguments: Value| {
            let mut arguments = arguments;
            server.name_frame("click", &mut arguments);
            arguments["screenshot_id"].clone()
        };
        let error = server.call("click", &json!({"x": 1, "y": 1})).unwrap().result;
        assert_eq!(error["content"][0]["text"], "take a screenshot first: mouse coordinates refer to a screenshot");

        let first = remember([0, 0, 1920, 1080]);
        seen(&first);
        // The answer with this one never reached the agent (it cancelled the call).
        let unseen = remember([10, 10, 100, 100]);
        assert_eq!(frame(json!({"x": 1})), json!(first));
        assert_eq!(frame(json!({"screenshot_id": null})), json!(first));
        assert_eq!(frame(json!({"screenshot_id": unseen})), json!(unseen));
        seen(&unseen);
        assert_eq!(frame(json!({})), json!(unseen));

        for _ in 0..MAX_SHOTS {
            remember([0, 0, 1, 1]);
        }
        assert!(server.shots().reference(Some(&first)).is_err());
    }

    #[test]
    fn a_misnamed_argument_is_refused_before_anything_is_sent() {
        let daemon = FakeDaemon::start(|_, _| executed());
        let server = daemon.server();
        let error = |tool: &str, arguments: Value| {
            let result = server.call(tool, &arguments).unwrap().result;
            assert_eq!(result["isError"], true, "{tool}");
            result["content"][0]["text"].as_str().unwrap().to_owned()
        };
        for tool in definitions() {
            assert!(error(tool.name, json!({"modifer": "ctrl"})).contains("\"modifer\""), "{}", tool.name);
            assert_eq!(tool.json()["inputSchema"]["additionalProperties"], false);
        }
        assert_eq!(
            error("click", json!({"x": 1, "y": 1, "double_click": true})),
            "click has no argument \"double_click\" (it takes button, double, modifiers, release_held, screenshot, screenshot_id, x, y)"
        );
        assert_eq!(error("info", json!({"verbose": true})), "info takes no arguments, not \"verbose\"");
        assert_eq!(error("click", json!([1, 2])), "the arguments must be an object");
        assert_eq!(daemon.rest(), []);
    }

    #[test]
    fn crops_stay_inside_the_screen_as_it_is_now() {
        let screen = (800, 600);
        assert_eq!(crop(&[[100, 100, 32, 32]], screen), Some([68, 68, 96, 96]));
        assert_eq!(crop(&[[0, 0, 32, 32], [768, 568, 32, 32]], screen), None);
        assert_eq!(crop(&[[768, 568, 32, 32]], screen), Some([736, 536, 64, 64]));
        // A switch from 1920x1080: the whole new screen changed.
        assert_eq!(crop(&[[0, 0, 800, 600]], screen), None);
        assert_eq!(crop(&[], screen), None);
    }

    fn content(server: &Server, tool: &str, arguments: Value) -> Value {
        let result = server.call(tool, &arguments).unwrap().result;
        assert_eq!(result["isError"], false, "{result}");
        serde_json::from_str(result["content"].as_array().unwrap().last().unwrap()["text"].as_str().unwrap()).unwrap()
    }

    #[test]
    fn a_wait_returns_the_change_at_most_max_width_wide() {
        let daemon = FakeDaemon::start(|line, _| {
            if line.starts_with("GET /api/agent/v1/wait") {
                Reply::json(
                    json!({"seq": 7, "changed": true, "timed_out": false, "changed_rects": [[0, 200, 1920, 100]], "screen": [1920, 1080], "display_enabled": true}),
                )
            } else {
                Reply::screenshot((1920, 1080), [0, 168, 1920, 164], (1280, 109))
            }
        });
        let meta = content(&daemon.server(), "wait_for_change", json!({}));
        assert_eq!(meta["wait"], json!({"seq": 7, "changed": true, "timed_out": false, "changed_rects": [[0, 200, 1920, 100]]}));
        assert!(meta["note"].as_str().unwrap().contains("the default frame"), "{meta}");
        daemon.next();
        assert_eq!(daemon.next(), Seen::Request("GET /api/agent/v1/screenshot?format=jpeg&max_width=1280&region=0%2C168%2C1920%2C164".into(), Value::Null));
    }

    #[test]
    fn a_zoom_is_limited_in_area_and_on_each_side() {
        let daemon = FakeDaemon::start(|_, _| executed());
        let server = daemon.server();
        let id = server.shots().remember(1920.0, 1080.0, [0, 0, 1920, 1080], (1920, 1080), 1, "i".into()).id;
        for (width, height) in [(1920, 300), (961, 600)] {
            let result = server.call("zoom", &json!({"x": 0, "y": 0, "width": width, "height": height, "screenshot_id": id})).unwrap().result;
            assert!(result["content"][0]["text"].as_str().unwrap().starts_with(&format!("the zoom area is {width}x{height} ")), "{result}");
        }
        assert_eq!(daemon.rest(), []);
    }

    #[test]
    fn an_unchanged_screen_says_when_the_display_is_off() {
        for enabled in [true, false] {
            let daemon = FakeDaemon::start(move |line, _| {
                let mut body = json!({"seq": 7, "changed": false, "timed_out": false, "changed_rects": [], "display_enabled": enabled});
                if line.starts_with("GET") {
                    body["screen"] = json!([1920, 1080]);
                }
                Reply::json(body)
            });
            let server = daemon.server();
            server.start_input();
            let act = content(&server, "key", json!({"keys": "a"}));
            let wait = content(&server, "wait_for_change", json!({}));
            for (answer, note) in [(act, enabled.then_some("the screen did not change")), (wait, None)] {
                assert_eq!(answer.get("note").and_then(Value::as_str), note, "{answer}");
                assert_eq!(answer.get("warning").and_then(Value::as_str), (!enabled).then_some(DISPLAY_OFF), "{answer}");
            }
        }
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
