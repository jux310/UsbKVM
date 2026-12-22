//! The `/kvm/*` calls of the web UI: keyboard and mouse input, USB, server info, Wi-Fi,
//! password and the events long-poll.

use std::cell::{Cell, RefCell};
use std::rc::Rc;

use usbkvm_api::{
    AgentsPauseRequest, AgentsStateResponse, Event, KeyEvent, KeyboardEventRequest, KeyboardLedsResponse, KvmInfoResponse, PasswordRequest, PointerEventItem,
    PointerEventRequest, PointerType, QueueCreatedResponse, UsbStateResponse, WifiAddRequest, WifiNetworksResponse, WifiRemoveRequest, WifiScanResponse,
};

use crate::dom::{console_error, sleep, spawn};
use crate::http::{Req, Res, check_ok, check_status, fetch, get_json, post_json, query, read_json, to_json};
use crate::key_queue::KeyQueue;

// ---- keyboard ----

thread_local! {
    static KEYS: Rc<KeyQueue> = KeyQueue::new(
        Box::new(|request| Box::pin(post_keyboard(request))),
        Box::new(spawn),
    );
}

async fn post_keyboard(request: KeyboardEventRequest) -> Res<()> {
    let response = fetch("/kvm/keyboard", Req { method: Some("POST"), json: Some(to_json(&request)), ..Default::default() }).await?;
    check_ok(&response).await
}

/// Sends `events` after those of earlier calls (see [`KeyQueue::send`]).
pub async fn send_keyboard(events: Vec<KeyEvent>) -> Res<()> {
    let queue = KEYS.with(Rc::clone);
    queue.send(events).await
}

/// Releases every key on the host.
pub async fn reset_keyboard() -> Res<()> {
    let queue = KEYS.with(Rc::clone);
    queue.reset().await
}

pub async fn keyboard_leds() -> Res<KeyboardLedsResponse> {
    let response = fetch("/kvm/keyboard/leds", Req::default()).await?;
    check_status(&response)?;
    read_json(&response).await
}

// ---- pointer ----

#[derive(Default)]
struct PointerQueue {
    boot: RefCell<Vec<PointerEventItem>>,
    absolute: RefCell<Vec<PointerEventItem>>,
    sending: Cell<bool>,
}

impl PointerQueue {
    fn pending(&self, kind: PointerType) -> &RefCell<Vec<PointerEventItem>> {
        match kind {
            PointerType::BootMouse => &self.boot,
            PointerType::AbsoluteMouse => &self.absolute,
        }
    }
}

thread_local! {
    static POINTER: Rc<PointerQueue> = Rc::new(PointerQueue::default());
}

/// Sends pointer events of the mouse `kind`: events that come while a request is on its way
/// go together in the next one (relative moves merged).
pub async fn send_pointer(kind: PointerType, events: Vec<PointerEventItem>) -> Res<()> {
    let queue = POINTER.with(Rc::clone);
    queue.pending(kind).borrow_mut().extend(events);
    while queue.sending.get() {
        sleep(1).await;
    }
    let mut events = std::mem::take(&mut *queue.pending(kind).borrow_mut());
    if events.is_empty() {
        return Ok(());
    }
    queue.sending.set(true);
    if kind == PointerType::BootMouse {
        merge_relative_moves(&mut events);
    }
    let result = post_pointer(PointerEventRequest { kind, events: events.into_iter().map(Some).collect(), reset: None, switch: None }).await;
    queue.sending.set(false);
    result
}

/// Releases the buttons with a reset; with `switch`, also makes `kind` the mouse the host
/// sees (a re-plug).
pub async fn reset_pointer(kind: PointerType, switch: bool) -> Res<()> {
    let queue = POINTER.with(Rc::clone);
    while !queue.pending(kind).borrow().is_empty() {
        sleep(10).await;
    }
    post_pointer(PointerEventRequest {
        kind,
        events: vec![Some(PointerEventItem { left: Some(false), ..Default::default() })],
        reset: Some(true),
        switch: switch.then_some(true),
    })
    .await
}

/// Releases every button with an ordinary event, not a reset: it can never switch the mouse
/// type, even from a tab that has not seen a change made in another one.
pub async fn release_pointer(kind: PointerType) -> Res<()> {
    send_pointer(kind, vec![PointerEventItem { left: Some(false), middle: Some(false), right: Some(false), ..Default::default() }]).await
}

async fn post_pointer(request: PointerEventRequest) -> Res<()> {
    let response = fetch("/kvm/pointer", Req { method: Some("POST"), json: Some(to_json(&request)), ..Default::default() }).await?;
    check_ok(&response).await
}

/// Consecutive relative moves added up while each axis stays within ±127.
pub fn merge_relative_moves(events: &mut Vec<PointerEventItem>) {
    let is_move = |e: &PointerEventItem| {
        e.x.is_some() && e.y.is_some() && e.left.is_none() && e.middle.is_none() && e.right.is_none() && e.wheel.is_none() && e.delay.is_none()
    };
    let mut i = 1;
    while i < events.len() {
        let (previous, current) = (&events[i - 1], &events[i]);
        if is_move(previous) && is_move(current) {
            let x = previous.x.unwrap() + current.x.unwrap();
            let y = previous.y.unwrap() + current.y.unwrap();
            if x.abs() <= 127 && y.abs() <= 127 {
                events[i - 1].x = Some(x);
                events[i - 1].y = Some(y);
                events.remove(i);
                continue;
            }
        }
        i += 1;
    }
}

/// One wheel notch per event, up for a negative delta, in every delta mode.
pub fn wheel_amount(delta: f64) -> i8 {
    if delta < 0.0 {
        1
    } else if delta > 0.0 {
        -1
    } else {
        0
    }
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

#[cfg(test)]
mod tests {
    use super::*;

    fn moved(x: i16, y: i16) -> PointerEventItem {
        PointerEventItem { x: Some(x), y: Some(y), ..Default::default() }
    }

    #[test]
    fn relative_moves_are_merged_within_range() {
        let click = PointerEventItem { left: Some(true), ..Default::default() };
        let mut events = vec![moved(100, 0), moved(20, 5), moved(10, 0), click.clone(), moved(1, 1)];
        merge_relative_moves(&mut events);
        assert_eq!(events, [moved(120, 5), moved(10, 0), click, moved(1, 1)]);
    }

    #[test]
    fn wheel_events_in_every_delta_mode() {
        assert_eq!(wheel_amount(-3.0), 1);
        assert_eq!(wheel_amount(2.0), -1);
        assert_eq!(wheel_amount(1.0), -1);
        assert_eq!(wheel_amount(0.0), 0);
    }
}
