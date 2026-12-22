//! Request and response bodies of `/kvm/*` (camelCase) and `/api/agent/v1/*` (snake_case),
//! serialized by [`to_json_bytes`]. Shared by the daemon (`crates/usbkvm`) and the web UI
//! (`crates/webui`, WebAssembly), so both build against the same types. Also the Caps Lock
//! rule of the keyboard layouts ([`undo_caps_lock`]), which both type text with.

mod caps_lock;

pub use caps_lock::undo_caps_lock;

use serde::{Deserialize, Deserializer, Serialize};

/// Hash of this crate's sources (`build.rs`): a daemon and a web UI with the same hash speak
/// the same API.
pub const SOURCE_HASH: &str = env!("USBKVM_API_HASH");

// ---- /kvm/keyboard, /kvm/pointer ----

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct KeyboardEventRequest {
    /// Each entry must be non-null; null entries are rejected by validation.
    pub keys: Vec<Option<KeyEvent>>,
    #[serde(default, deserialize_with = "non_null", skip_serializing_if = "Option::is_none")]
    pub reset: Option<bool>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct KeyEvent {
    /// HID keyboard usage, 1 to 255.
    pub scan_code: u8,
    pub is_down: bool,
    /// Milliseconds to wait before this key event.
    #[serde(default, deserialize_with = "non_null", skip_serializing_if = "Option::is_none")]
    pub delay: Option<u8>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum PointerType {
    BootMouse,
    AbsoluteMouse,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct PointerEventRequest {
    #[serde(rename = "type")]
    pub kind: PointerType,
    /// Each entry must be non-null; null entries are rejected by validation.
    pub events: Vec<Option<PointerEventItem>>,
    #[serde(default, deserialize_with = "non_null", skip_serializing_if = "Option::is_none")]
    pub reset: Option<bool>,
    /// The user changed the mouse type: `type` may become the mouse function the host sees
    /// (a re-plug; needs `--allow-replug`). Without it the request never switches.
    #[serde(default, deserialize_with = "non_null", skip_serializing_if = "Option::is_none")]
    pub switch: Option<bool>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct PointerEventItem {
    /// true: press, false: release, absent: unchanged.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub left: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub middle: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub right: Option<bool>,
    /// Screen pixels for the absolute mouse, relative movement for the boot mouse.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub x: Option<i16>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub y: Option<i16>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wheel: Option<i8>,
    /// Milliseconds to wait before this event.
    #[serde(default, deserialize_with = "non_null", skip_serializing_if = "Option::is_none")]
    pub delay: Option<u8>,
}

// ---- /kvm/keyboard/leds, /kvm/usb/*, /kvm/events ----

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct KeyboardLedsResponse {
    pub num_lock: bool,
    pub caps_lock: bool,
    pub scroll_lock: bool,
    pub compose: bool,
    pub kana: bool,
}

impl KeyboardLedsResponse {
    /// From the HID LED output report (bit 0 Num Lock to bit 4 Kana).
    pub fn from_report(report: u8) -> Self {
        Self { num_lock: report & 1 != 0, caps_lock: report & 2 != 0, scroll_lock: report & 4 != 0, compose: report & 8 != 0, kana: report & 16 != 0 }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct UsbStateResponse {
    pub attached: bool,
    /// The absolute mouse is the mouse function the host sees (otherwise the relative one).
    pub absolute_mouse: bool,
}

/// `GET /kvm/info`: server settings the web UI follows.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct KvmInfoResponse {
    /// `--keyboard-layout`: the host's layout, the default for "Send text".
    pub keyboard_layout: String,
    /// `--allow-replug`: the web UI may switch the mouse type and disconnect USB (each one
    /// is a re-plug).
    pub replug_allowed: bool,
    pub agents: AgentsStateResponse,
    /// `--password-file`: a password can be set from the web UI.
    pub password_available: bool,
    /// The APIs need the password: the lock screen's session cookie, or HTTP Basic (any
    /// user name).
    pub password_set: bool,
    /// `--nmcli`: the web UI can add and remove the Pi's Wi-Fi networks.
    pub wifi_available: bool,
    /// The request came over the Pi's setup network (`--setup-ap`): only the Wi-Fi setup
    /// is offered there.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub setup_network: bool,
}

/// `POST /kvm/password`: a new password, or `null` (or empty) to remove it.
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct PasswordRequest {
    pub password: Option<String>,
}

/// `POST /kvm/login`: the web UI's lock screen. The answer sets the session cookie.
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct LoginRequest {
    pub password: String,
}

/// `POST /kvm/screen.webrtc`: the browser's SDP offer. The response starts with the answer
/// (u32 little-endian length, then the SDP) and stays open while the session runs.
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct WebRtcOffer {
    pub sdp: String,
}

/// A saved Wi-Fi network of the Pi.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct WifiNetwork {
    /// NetworkManager's connection UUID.
    pub id: String,
    pub ssid: String,
    /// The Pi is connected through it (removing it cuts the Pi's link).
    pub connected: bool,
}

/// `GET /kvm/wifi`, and the answer to adding or removing one.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct WifiNetworksResponse {
    pub networks: Vec<WifiNetwork>,
    /// The Pi is on its setup access point (`--setup-ap`): a network added now is tried at
    /// once.
    #[serde(default)]
    pub access_point: bool,
    /// A network added on the access point that the Pi is trying now.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub joining: Option<String>,
    /// The network the Pi joined from the setup network, and its address there; the setup
    /// network goes off shortly after.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub joined: Option<WifiJoined>,
    /// Why the last network added on the access point could not be joined (it was forgotten).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub join_error: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct WifiJoined {
    pub ssid: String,
    /// The Pi's IPv4 address on that network, when it has one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub address: Option<String>,
}

/// `GET /kvm/wifi/scan`: the networks in range, strongest first.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct WifiScanResponse {
    pub networks: Vec<WifiVisible>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct WifiVisible {
    pub ssid: String,
    /// 0-100.
    pub signal: u8,
    /// It needs a password.
    pub secured: bool,
    /// It is one of the saved networks.
    pub saved: bool,
}

/// `POST /kvm/wifi/add`: an empty password is an open network.
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct WifiAddRequest {
    pub ssid: String,
    #[serde(default)]
    pub password: String,
}

/// `POST /kvm/wifi/remove`.
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct WifiRemoveRequest {
    pub id: String,
}

/// Agent activity, as `GET /kvm/info` and the `agents/state` event report it.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentsStateResponse {
    /// `/api/agent/v1/actions` answers 423 while paused.
    pub paused: bool,
    /// An action batch is running.
    pub active: bool,
    /// What the running (or last) batch does, e.g. "click (812, 340), text (12 characters)".
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub summary: Option<String>,
}

/// `POST /kvm/agents/pause`.
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct AgentsPauseRequest {
    pub paused: bool,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct QueueCreatedResponse {
    pub queue_id: String,
}

/// One event of `/kvm/events`, tagged with `type`.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(tag = "type")]
pub enum Event {
    #[serde(rename = "usb/state")]
    UsbState(UsbStateResponse),
    #[serde(rename = "keyboard/leds")]
    KeyboardLeds(KeyboardLedsResponse),
    #[serde(rename = "agents/state")]
    AgentsState(AgentsStateResponse),
}

// ---- /api/agent/v1 ----

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub struct AgentActionsRequest {
    /// Required; null entries are rejected.
    pub actions: Vec<Option<AgentAction>>,
    /// Screenshot pixels per screen pixel of the coordinates used by the actions.
    #[serde(default)]
    pub scale: Option<f64>,
    /// Screen position [x, y] of the top-left corner of the screenshot the coordinates refer to.
    #[serde(default)]
    pub origin: Option<Vec<i32>>,
    #[serde(default)]
    pub screenshot_after: Option<AgentScreenshotAfter>,
    /// Release keys and buttons another client (the web UI) left held before running;
    /// otherwise the batch is refused with 409 while any are held.
    #[serde(default)]
    pub release_held: Option<bool>,
    /// Refuse the batch (409, nothing sent) if the screen changed after `since`, inside
    /// `region` when given: the screenshot the actions were planned on is out of date.
    #[serde(default)]
    pub expect_unchanged: Option<AgentExpectUnchanged>,
}

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub struct AgentExpectUnchanged {
    pub since: u32,
    /// The daemon instance the frame number comes from (`instance` of `/info` and
    /// screenshots); another one is refused: frame numbers restart with the daemon.
    #[serde(default)]
    pub instance: Option<String>,
    /// [x, y, width, height] in screen pixels.
    #[serde(default)]
    pub region: Option<Vec<i32>>,
}

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub struct AgentAction {
    /// key, text, move, click, double_click, right_click, drag, scroll or wait.
    #[serde(rename = "type")]
    pub kind: String,
    #[serde(default)]
    pub keys: Option<String>,
    #[serde(default)]
    pub text: Option<String>,
    #[serde(default)]
    pub x: Option<f64>,
    #[serde(default)]
    pub y: Option<f64>,
    #[serde(default)]
    pub to_x: Option<f64>,
    #[serde(default)]
    pub to_y: Option<f64>,
    #[serde(default)]
    pub button: Option<String>,
    #[serde(default)]
    pub direction: Option<String>,
    #[serde(default)]
    pub amount: Option<i32>,
    #[serde(default)]
    pub ms: Option<i32>,
    #[serde(default)]
    pub repeat: Option<i32>,
    #[serde(default)]
    pub hold_ms: Option<i32>,
    #[serde(default)]
    pub delay_ms: Option<i32>,
    #[serde(default)]
    pub skip_untypeable: Option<bool>,
    /// Modifier keys held during a pointer action, e.g. "ctrl" or "ctrl+shift".
    #[serde(default)]
    pub modifiers: Option<String>,
}

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub struct AgentScreenshotAfter {
    #[serde(default)]
    pub settle_ms: Option<i32>,
    #[serde(default)]
    pub timeout_ms: Option<i32>,
    #[serde(default)]
    pub require_change: Option<bool>,
    #[serde(default)]
    pub format: Option<String>,
    #[serde(default)]
    pub max_width: Option<i32>,
    #[serde(default)]
    pub quality: Option<i32>,
    /// [x, y, width, height] to capture, in screen pixels.
    #[serde(default)]
    pub region: Option<Vec<i32>>,
    /// [x, y, width, height] to watch for the change and the settle; default: `region`.
    #[serde(default)]
    pub watch_region: Option<Vec<i32>>,
    /// Without `require_change`: how long to wait for the screen to start changing before
    /// taking it as unchanged (default 1000, at most `timeout_ms`).
    #[serde(default)]
    pub change_timeout_ms: Option<i32>,
    /// Capture only the part that changed (padded) when it is small, instead of `region`.
    #[serde(default)]
    pub crop_to_changes: Option<bool>,
    /// No image when the screen did not change.
    #[serde(default)]
    pub omit_unchanged: Option<bool>,
}

#[derive(Debug, Clone, Default, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub struct AgentErrorResponse {
    pub error: String,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub action_index: Option<i32>,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub executed: Option<i32>,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub untypeable: Option<Vec<String>>,
    /// Keys and buttons held by another client (409).
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub held: Option<Vec<String>>,
}

impl AgentErrorResponse {
    pub fn new(error: impl Into<String>) -> Self {
        Self { error: error.into(), ..Default::default() }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub struct AgentWaitResponse {
    pub seq: u32,
    pub changed: bool,
    pub timed_out: bool,
    /// Up to 8 [x, y, width, height] rectangles (screen pixels, 32-pixel tiles) covering
    /// what changed after `since`; null when that is too long ago to know.
    pub changed_rects: Option<Vec<Vec<i32>>>,
    /// [width, height] of the screen now.
    pub screen: Vec<i32>,
    /// `false`: the host is not using the display, so an unchanged screen says nothing about it.
    pub display_enabled: bool,
}

#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub struct AgentActionsResponse {
    pub executed: i32,
    /// The frame before the first action (pass it to `/wait?since=` to wait for their effect).
    pub seq_before: u32,
    pub seq: u32,
    /// Up to 8 [x, y, width, height] rectangles covering what changed after `seq_before`;
    /// null when unknown (too many updates since).
    pub changed_rects: Option<Vec<Vec<i32>>>,
    /// `false`: the host is not using the display, so its screen does not show what the
    /// actions did.
    pub display_enabled: bool,
    /// With `screenshot_after`: whether the screen changed, and whether the wait gave up.
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub changed: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub timed_out: Option<bool>,
    /// Characters that were skipped because the keyboard layout cannot type them.
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub untypeable: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub screenshot: Option<AgentScreenshotResult>,
}

#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub struct AgentScreenshotResult {
    /// `jpeg` or `png`.
    pub format: String,
    pub width: i32,
    pub height: i32,
    pub scale: f64,
    /// [x, y, width, height] in screen pixels.
    pub region: Vec<i32>,
    /// [width, height] of the whole screen.
    pub screen: Vec<i32>,
    /// The daemon instance `seq` belongs to.
    pub instance: String,
    pub seq: u32,
    pub changed: bool,
    pub timed_out: bool,
    /// Image bytes, base64.
    pub data: String,
}

#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub struct AgentInfoResponse {
    pub api: String,
    pub screen: AgentScreenInfo,
    pub seq: u32,
    pub usb: AgentUsbInfo,
    pub display_enabled: bool,
    pub absolute_mouse: bool,
    pub keyboard_leds: AgentKeyboardLeds,
    /// The host's keyboard layout that text is typed with (`--keyboard-layout`).
    pub keyboard_layout: String,
    /// Changes with every daemon start: frame numbers count from the start.
    pub instance: String,
    /// Keys and buttons held now (by the web UI: a batch refuses to run over them); null
    /// while input is being sent.
    pub held: Option<Vec<String>>,
    /// Paused from the web UI: action batches get 423.
    pub paused: bool,
    /// Milliseconds since the screen last changed; null before the first change.
    pub last_change_ms: Option<u64>,
    pub limits: AgentLimits,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub struct AgentScreenInfo {
    pub width: i32,
    pub height: i32,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub struct AgentUsbInfo {
    /// Lower-case UDC state name: notattached, attached, powered, default, address, configured, suspended, ...
    pub state: String,
    pub attached: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub struct AgentKeyboardLeds {
    pub num_lock: bool,
    pub caps_lock: bool,
    pub scroll_lock: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub struct AgentLimits {
    pub max_actions: i32,
    pub max_text_length: i32,
    pub max_wait_ms: i32,
    pub max_timeout_ms: i32,
}

/// A property that may be absent but not `null` (`null` is rejected with a 400).
fn non_null<'de, D: Deserializer<'de>, T: Deserialize<'de>>(deserializer: D) -> Result<Option<T>, D::Error> {
    T::deserialize(deserializer).map(Some)
}

/// Compact JSON of an API body.
pub fn to_json_bytes<T: Serialize + ?Sized>(value: &T) -> Vec<u8> {
    serde_json::to_vec(value).expect("serializing to memory cannot fail")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn events_are_tagged() {
        let events =
            vec![Event::UsbState(UsbStateResponse { attached: true, absolute_mouse: true }), Event::KeyboardLeds(KeyboardLedsResponse::from_report(2))];
        assert_eq!(
            String::from_utf8(to_json_bytes(&events)).unwrap(),
            r#"[{"type":"usb/state","attached":true,"absoluteMouse":true},{"type":"keyboard/leds","numLock":false,"capsLock":true,"scrollLock":false,"compose":false,"kana":false}]"#
        );
    }

    #[test]
    fn pointer_type_by_name() {
        let p: PointerEventRequest = serde_json::from_str(r#"{"type":"AbsoluteMouse","events":[{}]}"#).unwrap();
        assert_eq!(p.kind, PointerType::AbsoluteMouse);
        assert!(serde_json::from_str::<PointerEventRequest>(r#"{"type":"absolutemouse","events":[{}]}"#).is_err());
        assert!(serde_json::from_str::<PointerEventRequest>(r#"{"type":0,"events":[{}]}"#).is_err());
    }

    #[test]
    fn absent_request_fields_are_left_out() {
        let k = KeyboardEventRequest { keys: vec![Some(KeyEvent { scan_code: 4, is_down: true, delay: None })], reset: None };
        assert_eq!(serde_json::to_string(&k).unwrap(), r#"{"keys":[{"scanCode":4,"isDown":true}]}"#);
        let p = PointerEventRequest {
            kind: PointerType::BootMouse,
            events: vec![Some(PointerEventItem { x: Some(-3), y: Some(1), ..Default::default() })],
            reset: None,
            switch: None,
        };
        let json = serde_json::to_string(&p).unwrap();
        assert_eq!(json, r#"{"type":"BootMouse","events":[{"x":-3,"y":1}]}"#);
        // What the web UI sends, the server reads back.
        let back: PointerEventRequest = serde_json::from_str(&json).unwrap();
        assert_eq!(back.events[0], p.events[0]);
    }
}
