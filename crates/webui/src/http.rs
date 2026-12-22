//! Requests to the `/kvm/*` API: errors are messages for a notice.

use serde::Serialize;
use serde::de::DeserializeOwned;
use wasm_bindgen::JsCast;
use wasm_bindgen_futures::JsFuture;
use web_sys::{AbortSignal, Headers, RequestCache, RequestInit, Response};

use crate::dom::{error_message, window};

pub type Res<T> = Result<T, String>;

#[derive(Default)]
pub struct Req<'a> {
    pub method: Option<&'a str>,
    pub accept: Option<&'a str>,
    /// JSON body (`Content-Type: application/json`).
    pub json: Option<String>,
    pub signal: Option<&'a AbortSignal>,
    pub no_store: bool,
    /// Sent to the end even if the page goes meanwhile.
    pub keepalive: bool,
}

/// A request to the server, marked with `UsbKVM-Web` so a 401 comes without a Basic
/// challenge (which would open the browser's own password prompt). Once it answers 401, the
/// lock screen shows and requests wait for the page to load again (after the password is
/// entered), except those of the lock screen and those that finish the input: what was held when
/// the page locked still has to be released.
pub async fn fetch(url: &str, req: Req<'_>) -> Res<Response> {
    let lock_screen = url == "/kvm/login" || url == "/kvm/logout";
    let input = url == "/kvm/keyboard" || url == "/kvm/pointer";
    if crate::lock::is_locked() && !lock_screen && !input {
        std::future::pending::<()>().await;
    }
    let init = RequestInit::new();
    let headers = Headers::new().map_err(|e| error_message(&e))?;
    let _ = headers.set("UsbKVM-Web", "1");
    if let Some(method) = req.method {
        init.set_method(method);
    }
    if let Some(accept) = req.accept {
        let _ = headers.set("Accept", accept);
    }
    if let Some(json) = &req.json {
        let _ = headers.set("Content-Type", "application/json");
        init.set_body(&json.into());
    }
    init.set_headers(&headers);
    if let Some(signal) = req.signal {
        init.set_signal(Some(signal));
    }
    if req.no_store {
        init.set_cache(RequestCache::NoStore);
    }
    if req.keepalive {
        let _ = js_sys::Reflect::set(&init, &"keepalive".into(), &true.into());
    }
    let response: Response = JsFuture::from(window().fetch_with_str_and_init(url, &init)).await.map_err(|e| error_message(&e))?.unchecked_into();
    if response.status() == 401 && !lock_screen {
        crate::lock::show();
        std::future::pending::<()>().await;
    }
    Ok(response)
}

/// `"<status> <statusText>"`, the error of a failed request without a reason.
pub fn status_text(response: &Response) -> String {
    format!("{} {}", response.status(), response.status_text())
}

pub fn content_type(response: &Response) -> String {
    response.headers().get("Content-Type").ok().flatten().unwrap_or_default()
}

pub async fn text(response: &Response) -> Res<String> {
    let promise = response.text().map_err(|e| error_message(&e))?;
    let value = JsFuture::from(promise).await.map_err(|e| error_message(&e))?;
    Ok(value.as_string().unwrap_or_default())
}

/// An error for a failed response, with the server's text/plain reason when it gave one.
pub async fn check_ok(response: &Response) -> Res<()> {
    if response.ok() {
        return Ok(());
    }
    let mut reason = String::new();
    if content_type(response).starts_with("text/plain") {
        reason = text(response).await.unwrap_or_default().trim().to_owned();
    }
    Err(if reason.is_empty() { status_text(response) } else { reason })
}

/// An error for a failed response, without reading its body.
pub fn check_status(response: &Response) -> Res<()> {
    if response.ok() { Ok(()) } else { Err(status_text(response)) }
}

/// The body as `T`: the boundary where the server's JSON becomes typed (the types are the
/// server's own, from `usbkvm-api`).
pub async fn read_json<T: DeserializeOwned>(response: &Response) -> Res<T> {
    let kind = content_type(response).to_ascii_lowercase();
    if !(kind == "application/json" || kind.starts_with("application/json;")) {
        return Err("Invalid response".into());
    }
    serde_json::from_str(&text(response).await?).map_err(|e| format!("Invalid response: {e}"))
}

pub fn to_json<T: Serialize>(value: &T) -> String {
    serde_json::to_string(value).expect("serializing to memory cannot fail")
}

/// GET with `Accept: application/json`, failing on an error status.
pub async fn get_json<T: DeserializeOwned>(url: &str) -> Res<T> {
    let response = fetch(url, Req { accept: Some("application/json"), ..Default::default() }).await?;
    check_status(&response)?;
    read_json(&response).await
}

/// POST of a JSON body, answered with JSON; errors carry the server's reason.
pub async fn post_json<B: Serialize, T: DeserializeOwned>(url: &str, body: &B) -> Res<T> {
    let response = fetch(url, Req { method: Some("POST"), accept: Some("application/json"), json: Some(to_json(body)), ..Default::default() }).await?;
    check_ok(&response).await?;
    read_json(&response).await
}

/// `?key=value` for the given pairs (empty without any).
pub fn query(pairs: &[(&str, String)]) -> String {
    if pairs.is_empty() {
        return String::new();
    }
    let params = web_sys::UrlSearchParams::new().expect("URLSearchParams");
    for (key, value) in pairs {
        params.append(key, value);
    }
    format!("?{}", String::from(params.to_string()))
}
