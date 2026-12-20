//! The UsbKVM HTTP(S) API: the agent API (`/api/agent/v1`) and the web UI's Wi-Fi
//! settings (`/kvm/wifi`); requests, retries and errors as tool messages.

use std::time::Duration;

use base64::Engine;
use serde_json::Value;

pub const AGENT: &str = "/api/agent/v1";
/// A full-resolution PNG screenshot stays well under this.
const MAX_BODY: u64 = 64 * 1024 * 1024;

pub struct Settings {
    pub url: String,
    pub insecure: bool,
    /// Only from the environment: a command line is visible to every local user.
    pub password: Option<String>,
    pub max_width: u32,
}

pub struct Client {
    pub settings: Settings,
    agent: ureq::Agent,
    authorization: Option<String>,
}

/// A response: status, headers and body.
pub struct Response {
    pub headers: ureq::http::HeaderMap,
    pub body: Vec<u8>,
}

impl Response {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers.get(name).and_then(|v| v.to_str().ok())
    }

    pub fn json(&self) -> Result<Value, String> {
        serde_json::from_slice(&self.body).map_err(|e| format!("UsbKVM sent invalid JSON: {e}"))
    }
}

impl Client {
    pub fn new(settings: Settings) -> Self {
        let tls = ureq::tls::TlsConfig::builder().disable_verification(settings.insecure).build();
        let agent = ureq::Agent::config_builder()
            // Connecting fails fast; a response can take long (waits, settles, action batches).
            .timeout_connect(Some(Duration::from_secs(5)))
            .timeout_global(Some(Duration::from_secs(120)))
            .http_status_as_error(false)
            .tls_config(tls)
            .build()
            .into();
        let authorization = settings.password.as_ref().map(|p| format!("Basic {}", base64::engine::general_purpose::STANDARD.encode(format!("agent:{p}"))));
        Client { settings, agent, authorization }
    }

    fn url(&self, path: &str) -> String {
        format!("{}{path}", self.settings.url.trim_end_matches('/'))
    }

    /// GET with query parameters; sent again once after a transport error (a dead
    /// keep-alive connection after a reboot or a Wi-Fi drop), as a GET is safe to repeat.
    pub fn get(&self, path: &str, query: &[(&str, String)]) -> Result<Response, String> {
        let mut last = String::new();
        for _ in 0..2 {
            let mut request = self.agent.get(self.url(path));
            for (key, value) in query {
                request = request.query(*key, value);
            }
            if let Some(auth) = &self.authorization {
                request = request.header("Authorization", auth);
            }
            match request.call() {
                Ok(response) => return self.finish(response),
                Err(e) => last = format!("{e}"),
            }
        }
        Err(format!("cannot reach UsbKVM at {} (nothing was sent): {last}", self.settings.url))
    }

    /// POST of a JSON body, never repeated: it may have taken effect. `if_sent` tells the
    /// agent what to check when the request failed after it was sent.
    pub fn post(&self, path: &str, body: &Value, if_sent: &str) -> Result<Response, String> {
        let mut request = self.agent.post(self.url(path));
        if let Some(auth) = &self.authorization {
            request = request.header("Authorization", auth);
        }
        match request.send_json(body) {
            Ok(response) => self.finish(response),
            Err(e) if not_sent(&e) => Err(format!("cannot reach UsbKVM at {} (nothing was sent): {e}", self.settings.url)),
            Err(e) => Err(format!("the request to UsbKVM at {} failed after it was sent ({e}): {if_sent}", self.settings.url)),
        }
    }

    fn finish(&self, mut response: ureq::http::Response<ureq::Body>) -> Result<Response, String> {
        let status = response.status().as_u16();
        let body = response.body_mut().with_config().limit(MAX_BODY).read_to_vec().map_err(|e| format!("reading the UsbKVM response failed: {e}"))?;
        let headers = response.headers().clone();
        if (200..300).contains(&status) {
            return Ok(Response { headers, body });
        }
        if status == 401 {
            return Err(if self.settings.password.is_some() {
                "UsbKVM has a password (set in the web UI's Settings) and USBKVM_PASSWORD is wrong".into()
            } else {
                "UsbKVM has a password (set in the web UI's Settings): put it in USBKVM_PASSWORD".into()
            });
        }
        let text = String::from_utf8_lossy(&body).trim().to_owned();
        let detail = match serde_json::from_slice::<Value>(&body) {
            Ok(Value::Object(mut body)) => {
                let error = body.remove("error").and_then(|e| e.as_str().map(str::to_owned)).unwrap_or(text);
                if body.is_empty() { error } else { format!("{error} {}", Value::Object(body)) }
            }
            _ => text,
        };
        Err(format!("UsbKVM returned HTTP {status}: {detail}"))
    }
}

/// Whether the request failed before anything reached the device.
fn not_sent(error: &ureq::Error) -> bool {
    use ureq::Error::*;
    match error {
        HostNotFound | ConnectionFailed => true,
        Timeout(timeout) => matches!(timeout, ureq::Timeout::Resolve | ureq::Timeout::Connect),
        _ => false,
    }
}
