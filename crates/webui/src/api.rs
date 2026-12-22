//! The `/kvm/*` calls of the web UI: keyboard and mouse input, USB, server info, Wi-Fi,
//! password and the events long-poll.

use std::cell::RefCell;

use usbkvm_api::{
    AgentsPauseRequest, AgentsStateResponse, Event, KeyEvent, KeyboardEventRequest, KeyboardLedsResponse, KvmInfoResponse, PasswordRequest, PointerEventItem,
    PointerEventRequest, PointerType, QueueCreatedResponse, UsbStateResponse, WifiAddRequest, WifiNetworksResponse, WifiRemoveRequest, WifiScanResponse,
};

use crate::dom::console_error;
use crate::http::{Req, Res, check_ok, check_status, fetch, get_json, post_json, query, read_json, to_json};

// ---- keyboard ----

/// Sends keys to the host; `outlives_page` for the request of a page that is going.
pub async fn send_keyboard(events: Vec<KeyEvent>, outlives_page: bool) -> Res<()> {
    let request = KeyboardEventRequest { keys: events.into_iter().map(Some).collect(), reset: None };
    let response = fetch("/kvm/keyboard", Req { method: Some("POST"), json: Some(to_json(&request)), keepalive: outlives_page, ..Default::default() }).await?;
    check_ok(&response).await
}

pub async fn keyboard_leds() -> Res<KeyboardLedsResponse> {
    let response = fetch("/kvm/keyboard/leds", Req::default()).await?;
    check_status(&response)?;
    read_json(&response).await
}

// ---- pointer ----

/// Sends events of the mouse `kind`, which the host must have (it is never switched);
/// `outlives_page` for the request of a page that is going.
pub async fn send_pointer(kind: PointerType, events: Vec<PointerEventItem>, outlives_page: bool) -> Res<()> {
    post_pointer(PointerEventRequest { kind, events: events.into_iter().map(Some).collect(), reset: None, switch: None }, outlives_page).await
}

/// Makes `kind` the mouse the host sees (a re-plug).
pub async fn switch_pointer(kind: PointerType) -> Res<()> {
    let release = PointerEventItem { left: Some(false), ..Default::default() };
    post_pointer(PointerEventRequest { kind, events: vec![Some(release)], reset: Some(true), switch: Some(true) }, false).await
}

async fn post_pointer(request: PointerEventRequest, outlives_page: bool) -> Res<()> {
    let response = fetch("/kvm/pointer", Req { method: Some("POST"), json: Some(to_json(&request)), keepalive: outlives_page, ..Default::default() }).await?;
    check_ok(&response).await
}

// ---- USB, info, agents ----

pub async fn usb_state() -> Res<UsbStateResponse> {
    get_json("/kvm/usb/state").await
}

/// Attaches (or detaches) the USB device, waiting up to `timeout_ms` for the host.
pub async fn set_usb_attached(attach: bool, timeout_ms: u32) -> Res<UsbStateResponse> {
    let path = if attach { "/kvm/usb/attach" } else { "/kvm/usb/detach" };
    let url = format!("{path}{}", query(&[("timeout", timeout_ms.to_string())]));
    let response = fetch(&url, Req { method: Some("POST"), accept: Some("application/json"), ..Default::default() }).await?;
    check_ok(&response).await?;
    read_json(&response).await
}

pub async fn kvm_info() -> Res<KvmInfoResponse> {
    get_json("/kvm/info").await
}

pub async fn set_agents_paused(paused: bool) -> Res<AgentsStateResponse> {
    let body = to_json(&AgentsPauseRequest { paused });
    let response = fetch("/kvm/agents/pause", Req { method: Some("POST"), accept: Some("application/json"), json: Some(body), ..Default::default() }).await?;
    check_status(&response)?;
    read_json(&response).await
}

// ---- Wi-Fi, password ----

pub async fn wifi_networks() -> Res<WifiNetworksResponse> {
    let response = fetch("/kvm/wifi", Req { accept: Some("application/json"), ..Default::default() }).await?;
    check_ok(&response).await?;
    read_json(&response).await
}

/// The networks in range (a fresh scan takes a few seconds).
pub async fn wifi_scan() -> Res<WifiScanResponse> {
    let response = fetch("/kvm/wifi/scan", Req { accept: Some("application/json"), ..Default::default() }).await?;
    check_ok(&response).await?;
    read_json(&response).await
}

pub async fn add_wifi(ssid: String, password: String) -> Res<WifiNetworksResponse> {
    post_json("/kvm/wifi/add", &WifiAddRequest { ssid, password }).await
}

pub async fn remove_wifi(id: String) -> Res<WifiNetworksResponse> {
    post_json("/kvm/wifi/remove", &WifiRemoveRequest { id }).await
}

/// Sets the password, or removes it with `None`.
pub async fn set_password(password: Option<String>) -> Res<KvmInfoResponse> {
    post_json("/kvm/password", &PasswordRequest { password }).await
}

// ---- events ----

/// Long-polls `/kvm/events` until a request fails. The first request creates a queue; later
/// ones return the queued events (or 204 after the server's polling timeout). `on_new_queue`
/// reads the current state when a queue is created: events before it were missed. If it fails,
/// the queue is not kept, so the next call makes another one and reads the state again.
pub async fn poll_events(queue_id: &RefCell<Option<String>>, on_event: impl Fn(Event), on_new_queue: impl AsyncFn() -> Res<()>) -> Res<()> {
    loop {
        let id = queue_id.borrow().clone();
        let url = format!("/kvm/events{}", id.map(|id| query(&[("queueId", id)])).unwrap_or_default());
        let response = fetch(&url, Req { accept: Some("application/json"), ..Default::default() }).await?;
        check_status(&response)?;
        if response.status() == 204 {
            continue;
        }
        let value: serde_json::Value = read_json(&response).await?;
        match value {
            serde_json::Value::Array(events) => {
                for event in events {
                    match serde_json::from_value::<Event>(event.clone()) {
                        Ok(event) => on_event(event),
                        Err(_) => console_error(&format!("Received unknown event: {}", event.get("type").map(|t| t.to_string()).unwrap_or_default())),
                    }
                }
            }
            other => {
                let created: QueueCreatedResponse = serde_json::from_value(other).map_err(|_| "Received invalid queue ID".to_string())?;
                if created.queue_id.is_empty() {
                    return Err("Received invalid queue ID".into());
                }
                on_new_queue().await?;
                *queue_id.borrow_mut() = Some(created.queue_id);
            }
        }
    }
}
